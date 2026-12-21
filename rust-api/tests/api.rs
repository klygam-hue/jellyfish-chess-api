use reqwest::{StatusCode, blocking::Client};
use serde_json::{Value, json};
use shakmaty::{CastlingMode, Chess, Position, fen::Fen, uci::UciMove};
use std::{
    net::TcpListener,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn replay(mut board: Chess, line: &Value) -> Chess {
    for entry in line.as_array().unwrap() {
        let mv = entry["uci"]
            .as_str()
            .unwrap()
            .parse::<UciMove>()
            .unwrap()
            .to_move(&board)
            .unwrap();
        board.play_unchecked(mv);
    }
    board
}

#[test]
fn http_contract_and_review() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let token = "rust-integration-test-token-123456";
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_jellyfish-api"))
            .current_dir(root)
            .args(["--port", &port.to_string()])
            .env("JELLYFISH_API_TOKEN", token)
            .env("JELLYFISH_MEMORY_PATH", ":memory:")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if client
            .get(format!("{base}/v1/health"))
            .bearer_auth(token)
            .send()
            .is_ok_and(|response| response.status().is_success())
        {
            break;
        }
        assert!(
            Instant::now() < deadline && server.0.try_wait().unwrap().is_none(),
            "server failed to start"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let post = |path: &str, body: Value| {
        client
            .post(format!("{base}{path}"))
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .unwrap()
    };
    assert_eq!(
        client
            .get(format!("{base}/v1/health"))
            .send()
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post("/v1/plan", json!({"moves":["e2e5"]})).status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/v1/plan"))
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .body(" ".repeat(32769))
            .send()
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    for invalid in [json!(0), json!(381), json!(1.5), json!(true), json!("8")] {
        assert_eq!(
            post("/v1/analyze", json!({"max_depth":invalid})).status(),
            StatusCode::BAD_REQUEST
        );
    }
    let data: Value = serde_json::from_str(
        &post(
            "/v1/analyze",
            json!({"moves":["e4","e7e5"],"request_id":"game-1","max_depth":3,"time_ms":null}),
        )
        .error_for_status()
        .unwrap()
        .text()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(data["request_id"], "game-1");
    assert_eq!(data["plan"]["goal"], "develop");
    let search = &data["search"];
    assert_eq!(search["depth"], 3);
    assert_eq!(search["best_move"], search["variation"][0]);
    let board: Chess = data["position"]["fen"]
        .as_str()
        .unwrap()
        .parse::<Fen>()
        .unwrap()
        .into_position(CastlingMode::Standard)
        .unwrap();
    let review = &search["review"];
    assert_eq!(review["target_depth"], 3);
    let opponent = replay(board.clone(), &json!([search["best_move"].clone()]));
    for (board, lines) in [
        (board, &review["candidates"]),
        (opponent, &review["opponent_replies"]),
    ] {
        let lines = lines.as_array().unwrap();
        assert_eq!(lines.len(), 5);
        let mut roots = std::collections::HashSet::new();
        for line in lines {
            assert!(roots.insert(line["variation"][0]["uci"].as_str().unwrap()));
            replay(board.clone(), &line["variation"]);
        }
    }
    let cached: Value = serde_json::from_str(
        &post(
            "/v1/analyze",
            json!({"moves":["e4","e7e5"],"time_ms":null,"max_depth":3}),
        )
        .error_for_status()
        .unwrap()
        .text()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cached["search"]["cached"], true);
    assert_eq!(cached["search"]["nodes"], 0);
    assert_eq!(cached["search"]["best_move"], search["best_move"]);
    let mate = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";
    for depth in [
        json!(null),
        json!(95),
        json!(96),
        json!(190),
        json!(256),
        json!(380),
    ] {
        let data: Value = serde_json::from_str(
            &post(
                "/v1/analyze",
                json!({"fen":mate,"max_depth":depth,"time_ms":100}),
            )
            .error_for_status()
            .unwrap()
            .text()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(data["search"]["max_depth"], depth);
        assert_eq!(data["search"]["depth"], 1);
        assert_eq!(data["search"]["review"]["target_depth"], 24);
        assert_eq!(data["search"]["review"]["opponent_replies"], json!([]));
    }
}
