// SPDX-License-Identifier: GPL-3.0-or-later

mod build_native;
mod engine;
mod library;
mod memory;
mod model;
mod position;
mod review;
mod training;
mod uci;

use std::{
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Request, State},
    http::{StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use engine::{Engine, Limits, MAX_DEPTH, Search};
use position::{Game, color, fen, legal_uci, move_json, plan, soft_time};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shakmaty::{Chess, EnPassantMode, Position};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};
use uuid::Uuid;

const MAX_BODY: usize = 32 * 1024;

struct App {
    engine: Engine,
    token_digest: Option<[u8; 32]>,
    incoming: Arc<Semaphore>,
    analysis: Arc<Semaphore>,
    searchers: Arc<Semaphore>,
}

fn request_id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn reply(status: StatusCode, data: Value) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Json(data),
    )
        .into_response()
}

fn fail(id: &str, status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    reply(
        status,
        json!({"request_id": id, "error": {"code": code, "message": message.into()}}),
    )
}

fn bad_request(id: &str, message: impl Into<String>) -> Response {
    fail(id, StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn busy(id: &str, message: &str) -> Response {
    let mut response = fail(id, StatusCode::TOO_MANY_REQUESTS, "busy", message);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
    response
}

fn host_is_loopback(authority: &str) -> bool {
    let Ok(authority) = authority.parse::<Authority>() else {
        return false;
    };
    let host = authority.host().trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

async fn authorize(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    if let Some(expected) = &app.token_digest {
        let valid = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .is_some_and(|(scheme, token)| {
                let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
                scheme.eq_ignore_ascii_case("bearer") && bool::from(digest.ct_eq(expected))
            });
        if !valid {
            let mut response = fail(
                &request_id(),
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "A valid bearer token is required.",
            );
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
            return response;
        }
    } else {
        let local = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|addr| addr.ip().is_loopback());
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !local || !host_is_loopback(host) {
            return fail(
                &request_id(),
                StatusCode::FORBIDDEN,
                "loopback_only",
                "Configure a bearer token for remote access.",
            );
        }
    }
    next.run(request).await
}

fn score(board: &Chess, value: i32) -> Value {
    if value.abs() >= 29_000 {
        let winner = if value > 0 {
            board.turn()
        } else {
            !board.turn()
        };
        json!({"type": "mate", "plies": 30_000 - value.abs(), "winner": color(winner)})
    } else {
        json!({"type": "cp", "value": value})
    }
}

fn variation_json(board: &Chess, search: &Search, limit: usize) -> Option<Vec<Value>> {
    let mut replay = board.clone();
    let mut variation = Vec::new();
    for text in search.variation.iter().take(limit) {
        let mv = legal_uci(&replay, text)?;
        variation.push(move_json(&replay, mv));
        replay.play_unchecked(mv);
    }
    Some(variation)
}

fn parse_search_depth(value: &Value) -> Result<Option<i32>, &'static str> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_u64()
        .filter(|depth| (1..=MAX_DEPTH as u64).contains(depth))
        .map(|depth| Some(depth as i32))
        .ok_or("max_depth must be an integer from 1 to 380 or null.")
}

fn respond(
    engine: &Engine,
    game: &Game,
    analyze: bool,
    cap: f64,
    max_depth: Option<i32>,
    id: &str,
) -> Option<Value> {
    let board = &game.board;
    let outcome = game.outcome(true);
    let board_fen = fen(board, EnPassantMode::Legal);
    let evaluation = match outcome {
        Some((_, "checkmate")) => -30_000,
        Some(_) => 0,
        None => engine.evaluate(&board_fen)?,
    };
    let mut data = json!({
        "request_id": id,
        "position": {"fen": board_fen, "turn": color(board.turn()), "in_check": board.is_check(),
                     "result": outcome.map(|(result, _)| result), "termination": outcome.map(|(_, reason)| reason)},
        "static_evaluation": score(board, evaluation),
        "plan": null,
    });
    if analyze {
        data["search"] = Value::Null;
    }
    if outcome.is_some() {
        return Some(data);
    }
    let strategic = plan(board);
    data["plan"] = strategic.json(board);
    if analyze {
        let depth = max_depth.unwrap_or(0);
        let threads = engine.workers(depth, cap, 0);
        let review = review::review(
            engine,
            game,
            &strategic.hints(),
            Limits {
                cap,
                soft: soft_time(board, cap),
                depth,
                nodes: 0,
                roots: "",
                hash_mb: if threads > 1 { 64 } else { 16 },
                threads,
            },
            None,
        )?;
        let search = &review.best;
        let variation = variation_json(board, search, usize::MAX)?;
        let mut opponent = board.clone();
        opponent.play_unchecked(legal_uci(board, search.variation.first()?)?);
        let lines = |position: &Chess, searches: &[Search]| -> Option<Vec<Value>> {
            searches.iter().map(|line| Some(json!({
                "score": score(position, line.score), "depth": line.depth,
                "variation": variation_json(position, line, review.target_depth as usize)?,
                "nodes": line.nodes, "elapsed_ms": line.elapsed_ms, "stopped": line.stopped, "cached": line.cached,
            }))).collect()
        };
        data["search"] = json!({"best_move": variation.first()?, "variation": variation,
            "score": score(board, search.score), "depth": search.depth, "max_depth": max_depth, "nodes": search.nodes,
            "elapsed_ms": search.elapsed_ms, "stopped": search.stopped, "cached": search.cached,
            "review": {"target_depth": review.target_depth,
                "candidates": lines(board, &review.candidates)?,
                "opponent_position": fen(&opponent, EnPassantMode::Legal),
                "opponent_replies": lines(&opponent, &review.replies)?}});
    }
    Some(data)
}

async fn position(State(app): State<Arc<App>>, request: Request) -> Response {
    let generated_id = request_id();
    let media = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|raw| raw.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default();
    if !media.trim().eq_ignore_ascii_case("application/json") {
        return fail(
            &generated_id,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content_type",
            "Send Content-Type: application/json.",
        );
    }
    let analyze = request.uri().path() == "/v1/analyze";
    let Ok(reading) = app.incoming.clone().try_acquire_owned() else {
        return busy(&generated_id, "Too many requests are being read.");
    };
    let bytes = match timeout(Duration::from_secs(5), Bytes::from_request(request, &())).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err)) if err.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return fail(
                &generated_id,
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "The JSON body exceeds 32 KiB.",
            );
        }
        Ok(Err(_)) => {
            return fail(
                &generated_id,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "Could not read the JSON body.",
            );
        }
        Err(_) => {
            return fail(
                &generated_id,
                StatusCode::REQUEST_TIMEOUT,
                "body_timeout",
                "The request body took too long to arrive.",
            );
        }
    };
    let Ok(data) = serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes) else {
        return fail(
            &generated_id,
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "Send a well-formed JSON object.",
        );
    };
    drop(reading);
    let id = match data.get("request_id") {
        None => generated_id,
        Some(Value::String(id))
            if (1..=64).contains(&id.chars().count()) && !id.chars().any(char::is_control) =>
        {
            id.clone()
        }
        _ => {
            return bad_request(
                &generated_id,
                "request_id must be 1–64 printable characters.",
            );
        }
    };
    let (cap, max_depth) = if analyze {
        let cap = match data.get("time_ms") {
            None => 1.0,
            Some(Value::Null) => 0.0,
            Some(value) => match value.as_u64() {
                Some(ms @ 50..=10000) => ms as f64 / 1000.0,
                _ => {
                    return bad_request(
                        &id,
                        "time_ms must be an integer from 50 to 10000 or null.",
                    );
                }
            },
        };
        let max_depth = match data.get("max_depth").map_or(
            Ok(Some(if cap == 0.0 { review::REVIEW_DEPTH } else { 64 })),
            parse_search_depth,
        ) {
            Ok(depth) => depth,
            Err(message) => return bad_request(&id, message),
        };
        (cap, max_depth)
    } else {
        (1.0, None)
    };

    let Ok(permit) = app.analysis.clone().try_acquire_owned() else {
        return busy(&id, "Two requests are already running.");
    };
    let search_permit = if analyze {
        let workers = app.engine.workers(max_depth.unwrap_or(0), cap, 0);
        let Ok(permit) = app
            .searchers
            .clone()
            .acquire_many_owned(workers as u32)
            .await
        else {
            return busy(&id, "Analysis is unavailable.");
        };
        Some(permit)
    } else {
        None
    };
    let worker_id = id.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _search_permit = search_permit;
        match Game::from_json(&data) {
            Ok(game) => Ok(respond(
                &app.engine,
                &game,
                analyze,
                cap,
                max_depth,
                &worker_id,
            )),
            Err(message) => Err(message),
        }
    })
    .await
    {
        Ok(Ok(Some(data))) => reply(StatusCode::OK, data),
        Ok(Err(message)) => bad_request(&id, message),
        _ => fail(
            &id,
            StatusCode::INTERNAL_SERVER_ERROR,
            "engine_error",
            "The chess engine could not complete the request.",
        ),
    }
}

fn engine_directory() -> PathBuf {
    let relative = PathBuf::from("native/build");
    if relative.is_dir() {
        return relative;
    }
    if let Ok(exe) = env::current_exe() {
        for prefix in exe.ancestors().skip(1).take(4) {
            let directory = prefix.join(&relative);
            if directory.is_dir() {
                return directory;
            }
        }
    }
    relative
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut entry = env::args().skip(1).peekable();
    if entry
        .peek()
        .is_some_and(|argument| argument == "build-native")
    {
        entry.next();
        let mut root = None;
        let mut tune_native = false;
        for argument in entry {
            if argument == "--tune-native" {
                tune_native = true;
            } else if root.is_none() && !argument.starts_with('-') {
                root = Some(PathBuf::from(argument));
            } else {
                return Err(
                    "Usage: jellyfish-api build-native [PROJECT_DIRECTORY] [--tune-native]".into(),
                );
            }
        }
        return build_native::run(&root.map_or_else(env::current_dir, Ok)?, tune_native);
    }
    if entry.peek().is_some_and(|command| command == "train") {
        entry.next();
        return training::run(&engine_directory(), entry);
    }
    if let Some(command) = entry
        .peek()
        .filter(|command| {
            matches!(
                command.as_str(),
                "uci" | "play" | "analyze" | "import" | "book"
            )
        })
        .cloned()
    {
        entry.next();
        return if command == "uci" {
            uci::uci_loop()
        } else {
            uci::command(&command, entry)
        };
    }
    let mut host = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut port = 8796;
    let mut directory = engine_directory();
    let mut args = env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "-h" | "--help" => {
                println!("Usage: jellyfish-api [--host IP] [--port PORT] [--engine-dir DIRECTORY]");
                println!(
                    "       jellyfish-api <uci|play|analyze|import|book|train|build-native> [options]"
                );
                return Ok(());
            }
            "--host" => {
                let supplied = args.next().ok_or("--host needs an IP address")?;
                host = if supplied == "localhost" {
                    IpAddr::V4(Ipv4Addr::LOCALHOST)
                } else {
                    supplied.parse()?
                };
            }
            "--port" => port = args.next().ok_or("--port needs a value")?.parse()?,
            "--engine-dir" => {
                directory = PathBuf::from(args.next().ok_or("--engine-dir needs a path")?)
            }
            _ => return Err(format!("unknown argument: {flag}").into()),
        }
    }
    if port == 0 {
        return Err("--port must be 1–65535".into());
    }
    let token = env::var_os("JELLYFISH_API_TOKEN").or_else(|| env::var_os("SIMPLE_CAT_API_TOKEN"));
    let token_digest = if let Some(token) = token {
        let token = token
            .to_str()
            .ok_or("the API token must be printable ASCII")?;
        if token.len() < 24 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(
                "the API token must have at least 24 printable ASCII characters without spaces"
                    .into(),
            );
        }
        Some(Sha256::digest(token.as_bytes()).into())
    } else {
        if !host.is_loopback() {
            return Err(
                "set JELLYFISH_API_TOKEN before listening on a non-loopback address".into(),
            );
        }
        None
    };

    let engine = Engine::load(&directory)?;
    let searchers = Arc::new(Semaphore::new(engine.threads()));
    let app = Arc::new(App {
        engine,
        token_digest,
        incoming: Arc::new(Semaphore::new(16)),
        analysis: Arc::new(Semaphore::new(2)),
        searchers,
    });
    let router = Router::new()
        .route(
            "/v1/health",
            get(|| async {
                reply(
                    StatusCode::OK,
                    json!({"engine":"jellyfish","api_version":"v1","status":"ok"}),
                )
            }),
        )
        .route("/v1/plan", post(position))
        .route("/v1/analyze", post(position))
        .method_not_allowed_fallback(|| async {
            fail(
                &request_id(),
                StatusCode::METHOD_NOT_ALLOWED,
                "http_error",
                "Method Not Allowed",
            )
        })
        .fallback(|| async {
            fail(
                &request_id(),
                StatusCode::NOT_FOUND,
                "http_error",
                "Not Found",
            )
        })
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .with_state(app);
    let listener = TcpListener::bind(SocketAddr::new(host, port)).await?;
    println!(
        "jellyfish API listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    Ok(())
}
