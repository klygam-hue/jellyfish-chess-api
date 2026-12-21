use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use chrono::Local;
use serde_json::json;
use shakmaty::{
    CastlingMode, Chess, Color, EnPassantMode, Position, Square, fen::Fen, san::SanPlus,
};

use crate::{
    engine::{Control, Engine, Limits, MAX_DEPTH, Search},
    library::{self, Import},
    position::{Game, fen, legal_uci, move_json, plan, uci},
};

const START: &str = "startpos";

fn out(line: impl std::fmt::Display) {
    let mut stream = io::stdout().lock();
    let _ = writeln!(stream, "{line}").and_then(|_| stream.flush());
}

fn book_hints(game: &Game, book: Option<&PathBuf>) -> String {
    let mut weights = book.map_or_else(BTreeMap::new, |path| library::hints(path, &game.board));
    for (mv, weight) in plan(&game.board).candidates {
        *weights.entry(uci(mv)).or_default() += f64::from(weight) / 1000.0;
    }
    weights
        .into_iter()
        .map(|(mv, weight)| format!("{mv}:{weight}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn info(result: Search) {
    let score = if result.score.abs() >= 29_000 {
        format!(
            "mate {}",
            (30_000 - result.score.abs() + 1) / 2 * result.score.signum()
        )
    } else {
        format!("cp {}", result.score)
    };
    let nps = (result.nodes as f64 * 1000.0 / result.elapsed_ms.max(1.0)) as u64;
    out(format!(
        "info depth {} score {score} nodes {} nps {nps} time {} pv {}",
        result.depth,
        result.nodes,
        result.elapsed_ms as u64,
        result.variation.join(" ")
    ));
}

fn save_pgn(game: &Game, side: Color, path: &Path) -> std::io::Result<()> {
    let (white, black) = if side == Color::White {
        ("Human", "jellyfish")
    } else {
        ("jellyfish", "Human")
    };
    let result = game.outcome(true).map_or("*", |(result, _)| result);
    let mut pgn = format!(
        "[Event \"jellyfish local game\"]\n[Site \"?\"]\n[Date \"{}\"]\n[Round \"?\"]\n[White \"{white}\"]\n[Black \"{black}\"]\n[Result \"{result}\"]\n",
        Local::now().format("%Y.%m.%d")
    );
    let mut board: Chess = game
        .root_fen
        .parse::<Fen>()
        .expect("validated FEN")
        .into_position(CastlingMode::Standard)
        .expect("validated position");
    if board != Chess::default() {
        writeln!(pgn, "[SetUp \"1\"]\n[FEN \"{}\"]", game.root_fen).unwrap();
    }
    pgn.push('\n');
    for (index, text) in game.history.split_ascii_whitespace().enumerate() {
        let mv = legal_uci(&board, text).expect("validated move");
        if board.turn() == Color::White {
            write!(pgn, "{}. ", board.fullmoves()).unwrap();
        } else if index == 0 {
            write!(pgn, "{}... ", board.fullmoves()).unwrap();
        }
        write!(pgn, "{} ", SanPlus::from_move(board.clone(), mv)).unwrap();
        board.play_unchecked(mv);
    }
    writeln!(pgn, "{result}").unwrap();
    if let Some(folder) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(path, pgn)
}

fn print_board(game: &Game, side: Color) {
    let squares = (0_u32..64).map(Square::new).collect::<Vec<_>>();
    for row in 0..8 {
        let rank = if side == Color::White { 7 - row } else { row };
        let pieces = (0..8)
            .map(|column| {
                let file = if side == Color::White {
                    column
                } else {
                    7 - column
                };
                game.board
                    .board()
                    .piece_at(squares[rank * 8 + file])
                    .map_or('.', |piece| piece.char())
            })
            .map(|piece| piece.to_string())
            .collect::<Vec<_>>();
        out(format!(" {}  {}", rank + 1, pieces.join(" ")));
    }
    out(if side == Color::White {
        "    a b c d e f g h"
    } else {
        "    h g f e d c b a"
    });
}

fn parse_pos(tokens: &[&str]) -> Option<Game> {
    let split = tokens
        .iter()
        .position(|text| *text == "moves")
        .unwrap_or(tokens.len());
    let setup = &tokens[..split];
    let moves = tokens.get(split + 1..).unwrap_or_default();
    let start = match setup {
        ["startpos"] => START.to_owned(),
        ["fen", fields @ ..] if fields.len() == 6 => fields.join(" "),
        _ => return None,
    };
    Game::from_json(json!({"fen":start,"moves":moves}).as_object()?).ok()
}

pub fn uci_loop() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Arc::new(Engine::load(&crate::engine_directory())?);
    let mut game = parse_pos(&["startpos"]).unwrap();
    let mut worker: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)> = None;
    let mut threads = engine.threads();
    let default_hash = if threads > 1 { 64 } else { 32 };
    let mut hash = default_hash;
    let mut overhead = 30.0;
    let mut own_book = true;
    let mut book = PathBuf::from("data/book.sqlite3");
    let stop = |worker: &mut Option<(Arc<AtomicBool>, thread::JoinHandle<()>)>| {
        if let Some((flag, thread)) = worker.take() {
            flag.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
    };
    for line in io::stdin().lock().lines() {
        let line = line?;
        let tokens: Vec<_> = line.split_whitespace().collect();
        let Some((&command, args)) = tokens.split_first() else {
            continue;
        };
        match command {
            "uci" => {
                out("id name jellyfish Rust/C++ 1.3.1");
                out("id author klygam-hue");
                out(format!(
                    "option name Hash type spin default {default_hash} min 1 max 1024"
                ));
                out(format!(
                    "option name Threads type spin default {} min 1 max {}",
                    engine.threads(),
                    engine.max_threads()
                ));
                out("option name Clear Hash type button");
                out("option name OwnBook type check default true");
                out("option name BookFile type string default data/book.sqlite3");
                out("option name Move Overhead type spin default 30 min 0 max 5000");
                out("uciok");
            }
            "isready" => out("readyok"),
            "quit" => break,
            "stop" => stop(&mut worker),
            "ucinewgame" => {
                stop(&mut worker);
                engine.clear();
            }
            "position" => {
                stop(&mut worker);
                if let Some(position) = parse_pos(args) {
                    game = position;
                } else {
                    out("info string Invalid position or move");
                }
            }
            "setoption" => {
                stop(&mut worker);
                let Some(rest) = args.strip_prefix(&["name"]) else {
                    continue;
                };
                let split = rest
                    .iter()
                    .position(|word| *word == "value")
                    .unwrap_or(rest.len());
                let name = rest[..split].join(" ");
                let value = rest.get(split + 1..).unwrap_or_default().join(" ");
                match name.to_ascii_lowercase().as_str() {
                    "hash" => {
                        if let Ok(size @ 1..=1024) = value.parse() {
                            hash = size;
                        }
                    }
                    "threads" => {
                        if let Ok(count) = value.parse::<usize>()
                            && (1..=engine.max_threads()).contains(&count)
                        {
                            threads = count;
                        }
                    }
                    "clear hash" => engine.clear(),
                    "ownbook" => own_book = value.eq_ignore_ascii_case("true"),
                    "bookfile" => book = value.into(),
                    "move overhead" => {
                        if let Ok(ms @ 0..=5000) = value.parse::<u32>() {
                            overhead = f64::from(ms);
                        }
                    }
                    _ => {}
                }
            }
            "go" => {
                stop(&mut worker);
                let known = [
                    "wtime",
                    "btime",
                    "winc",
                    "binc",
                    "movestogo",
                    "movetime",
                    "depth",
                    "nodes",
                    "mate",
                    "infinite",
                    "ponder",
                    "searchmoves",
                ];
                let mut limits = BTreeMap::<&str, u64>::new();
                let mut roots = Vec::new();
                let mut infinite = false;
                let mut valid = true;
                let mut index = 0;
                while index < args.len() {
                    let key = args[index];
                    index += 1;
                    if key == "infinite" {
                        infinite = true;
                    } else if key == "searchmoves" {
                        while index < args.len() && !known.contains(&args[index]) {
                            if let Some(mv) = legal_uci(&game.board, args[index]) {
                                roots.push(uci(mv));
                            } else {
                                valid = false;
                            }
                            index += 1;
                        }
                        valid &= !roots.is_empty();
                    } else if key == "ponder" {
                        valid = false;
                    } else if known.contains(&key) {
                        if let Some(value) = args.get(index).and_then(|item| item.parse().ok()) {
                            limits.insert(key, value);
                            index += 1;
                        } else {
                            valid = false;
                        }
                    }
                }
                if !valid {
                    out("info string Invalid go arguments");
                    out("bestmove 0000");
                    continue;
                }
                let side = if game.board.turn() == Color::White {
                    ("wtime", "winc")
                } else {
                    ("btime", "binc")
                };
                let cap = if let Some(ms) = limits.get("movetime") {
                    ((*ms as f64 - overhead) / 1000.0).max(0.001)
                } else if !infinite && let Some(ms) = limits.get(side.0) {
                    let remaining = *ms as f64 / 1000.0;
                    let inset = *limits.get(side.1).unwrap_or(&0) as f64 / 1000.0;
                    (remaining / (*limits.get("movestogo").unwrap_or(&30)).max(1) as f64
                        + inset * 0.7)
                        .min(remaining * 0.2)
                        .min(remaining - overhead / 1000.0)
                        .max(0.001)
                } else if infinite
                    || ["depth", "nodes", "mate"]
                        .iter()
                        .any(|key| limits.contains_key(key))
                {
                    0.0
                } else {
                    5.0
                };
                let depth = limits
                    .get("depth")
                    .copied()
                    .unwrap_or_else(|| {
                        let default = if infinite { MAX_DEPTH as u64 } else { 64 };
                        limits
                            .get("mate")
                            .map_or(default, |mate| mate.saturating_mul(2))
                    })
                    .clamp(1, MAX_DEPTH as u64) as i32;
                let nodes = *limits.get("nodes").unwrap_or(&0);
                let roots = roots.join(" ");
                let cancel = Arc::new(AtomicBool::new(false));
                let requested = cancel.clone();
                let engine = engine.clone();
                let game = game.clone();
                let hints = book_hints(&game, own_book.then_some(&book));
                let search = thread::spawn(move || {
                    let limits = Limits {
                        cap,
                        soft: 0.0,
                        depth,
                        nodes,
                        roots: &roots,
                        hash_mb: hash,
                        threads,
                    };
                    let control = Some(Control {
                        stop: requested.clone(),
                        progress: Some(Box::new(info)),
                    });
                    let result = if infinite || nodes != 0 {
                        engine.run(&game.root_fen, &game.history, &hints, limits, control)
                    } else {
                        crate::review::review(&engine, &game, &hints, limits, control)
                            .map(|result| result.best)
                    };
                    if infinite {
                        while !requested.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(5));
                        }
                    }
                    let best = result
                        .and_then(|result| result.variation.into_iter().next())
                        .filter(|mv| legal_uci(&game.board, mv).is_some());
                    out(format!("bestmove {}", best.as_deref().unwrap_or("0000")));
                });
                worker = Some((cancel, search));
            }
            _ => {}
        }
    }
    stop(&mut worker);
    Ok(())
}

pub fn command(
    name: &str,
    mut args: impl Iterator<Item = String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fen_text = START.to_owned();
    let mut moves = Vec::new();
    let mut seconds: f64 = 5.0;
    let mut depth = 64;
    let mut nodes = 0;
    let mut hash = None;
    let mut threads = None;
    let mut output_json = false;
    let mut depth_only = false;
    let mut book = Some(PathBuf::from("data/book.sqlite3"));
    let mut save = PathBuf::from("data/jellyfish_game.pgn");
    let mut side = Color::White;
    let mut source = None;
    let mut year = 0;
    let mut month = 0;
    let mut count = 100;
    let mut max_games = 5000;
    let mut plies = 32;
    let mut minimum_rating = 0;
    let mut pgn_copy = None::<PathBuf>;
    let mut peek = args.by_ref().peekable();
    while let Some(flag) = peek.next() {
        match flag.as_str() {
            "-h" | "--help" => {
                match name {
                    "import" => out(
                        "Use import --file PATH | --lichess USER | --chesscom USER --year YEAR --month MONTH | --url URL [--count N] [--max-games N] [--plies N] [--min-elo N] [--save-pgn PATH] [--book PATH]",
                    ),
                    "book" => out("Use book [--fen FEN] [--book PATH]"),
                    _ => out(
                        "Use play or analyze [--fen FEN] [--moves MOVE ...] [--time SECONDS] [--depth PLIES] [--depth-only] [--nodes N] [--hash MB] [--threads N] [--book PATH] [--no-book]. Play accepts --color white|black|random and --save PATH. Analyze accepts --json.",
                    ),
                }
                return Ok(());
            }
            "--depth-only" => {
                depth_only = true;
                continue;
            }
            "--json" => {
                output_json = true;
                continue;
            }
            "--no-book" => {
                book = None;
                continue;
            }
            "--moves" => {
                while peek.peek().is_some_and(|p| !p.starts_with("--")) {
                    moves.push(peek.next().unwrap());
                }
                continue;
            }
            _ => {}
        }
        let value = peek.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--fen" => fen_text = value,
            "--time" => seconds = value.parse()?,
            "--depth" => depth = value.parse()?,
            "--nodes" => nodes = value.parse()?,
            "--hash" => hash = Some(value.parse()?),
            "--threads" => threads = Some(value.parse()?),
            "--book" => book = Some(value.into()),
            "--save" => save = value.into(),
            "--color" => {
                side = match value.as_str() {
                    "white" => Color::White,
                    "black" => Color::Black,
                    "random" => {
                        if uuid::Uuid::new_v4().as_u64_pair().1 & 1 == 0 {
                            Color::White
                        } else {
                            Color::Black
                        }
                    }
                    _ => return Err("invalid color".into()),
                }
            }
            "--file" | "--lichess" | "--chesscom" | "--url" if source.is_none() => {
                source = Some((flag, value))
            }
            "--year" => year = value.parse()?,
            "--month" => month = value.parse()?,
            "--count" => count = value.parse()?,
            "--max-games" => max_games = value.parse()?,
            "--plies" => plies = value.parse()?,
            "--min-elo" => minimum_rating = value.parse()?,
            "--save-pgn" => pgn_copy = Some(value.into()),
            _ => return Err(format!("unknown argument {flag}").into()),
        }
    }
    if name == "import" {
        if !(1..=100_000).contains(&max_games) || !(1..=300).contains(&plies) {
            return Err("invalid --max-games or --plies".into());
        }
        let (kind, source) = source.ok_or("provide a PGN source")?;
        let input = if kind == "--lichess" {
            Import::lichess(&source, count)?
        } else {
            let data = if kind == "--file" {
                if std::fs::metadata(&source)?.len() > library::MAX_PGN as u64 {
                    return Err("PGN too large".into());
                }
                json!({"kind":"file","source":std::fs::read_to_string(source)?})
            } else {
                json!({"kind":kind.trim_start_matches("--"),"source":source,"year":year,"month":month})
            };
            Import::from_request(&data)?
        };
        out(library::import_with(
            &book.unwrap_or_else(|| "data/book.sqlite3".into()),
            input,
            max_games,
            plies,
            minimum_rating,
            pgn_copy.as_deref(),
        )?);
        return Ok(());
    }
    let mut game = Game::from_json(json!({"fen":fen_text,"moves":moves}).as_object().unwrap())?;
    if name == "book" {
        for (mv, weight) in library::hints(
            &book.unwrap_or_else(|| "data/book.sqlite3".into()),
            &game.board,
        ) {
            out(format!("{mv} {weight:.3}"));
        }
        return Ok(());
    }
    if !seconds.is_finite()
        || seconds <= 0.0
        || !(1..=MAX_DEPTH).contains(&depth)
        || hash.is_some_and(|size| !(1..=1024).contains(&size))
    {
        return Err("invalid search limits".into());
    }
    let engine = Engine::load(&crate::engine_directory())?;
    let threads = threads.unwrap_or_else(|| engine.threads());
    if !(1..=engine.max_threads()).contains(&threads) {
        return Err(format!("--threads must be from 1 to {}", engine.max_threads()).into());
    }
    let hash = hash.unwrap_or(if threads > 1 { 64 } else { 32 });
    let search = |game: &Game| {
        crate::review::review(
            &engine,
            game,
            &book_hints(game, book.as_ref()),
            Limits {
                cap: if depth_only { 0.0 } else { seconds },
                soft: 0.0,
                depth,
                nodes,
                roots: "",
                hash_mb: hash,
                threads,
            },
            None,
        )
    };
    if name == "analyze" {
        let review = search(&game).ok_or("search failed")?;
        let result = review.best;
        let mv = result
            .variation
            .first()
            .and_then(|text| legal_uci(&game.board, text));
        if output_json {
            let score_text = if result.score.abs() >= 29_000 {
                format!(
                    "Mate {}",
                    (30_000 - result.score.abs() + 1) / 2 * result.score.signum()
                )
            } else {
                format!("{:+.2}", f64::from(result.score) / 100.0)
            };
            out(json!({
                "move": mv.map(uci), "san": mv.map(|mv|SanPlus::from_move(game.board.clone(),mv).to_string()),
                "score": result.score, "score_cp": result.score, "score_text": score_text,
                "depth": result.depth, "nodes": result.nodes, "elapsed": result.elapsed_ms/1000.0,
                "stopped": result.stopped, "cached": result.cached, "pv": result.variation,
                "review": {"target_depth": review.target_depth, "candidates": review.candidates, "opponent_replies": review.replies}
            }));
        } else {
            info(result);
        }
        return Ok(());
    }
    out("jellyfish. Enter a move in SAN or UCI, or type 'help'.");
    let mut lines = io::stdin().lock().lines();
    loop {
        print_board(&game, side);
        if let Some((result, reason)) = game.outcome(true) {
            out(format!("{result} ({reason})"));
            break;
        }
        let next = if game.board.turn() == side {
            out("Your move:");
            let Some(input) = lines.next() else { break };
            let input = input?;
            let text = input.trim();
            let (command, value) = text.split_once(' ').unwrap_or((text, ""));
            match command.to_ascii_lowercase().as_str() {
                "q" | "quit" | "exit" => break,
                "help" => out("moves, fen, undo, hint, save [file.pgn], quit"),
                "moves" => out(game
                    .board
                    .legal_moves()
                    .iter()
                    .map(|&mv| SanPlus::from_move(game.board.clone(), mv).to_string())
                    .collect::<Vec<_>>()
                    .join(" ")),
                "fen" => out(fen(&game.board, EnPassantMode::Legal)),
                "undo" => {
                    let mut history: Vec<_> = game.history.split_whitespace().collect();
                    let _ = history.pop();
                    if game.board.turn() == side {
                        let _ = history.pop();
                    }
                    game = Game::from_json(
                        json!({"fen":game.root_fen,"moves":history})
                            .as_object()
                            .unwrap(),
                    )?;
                    engine.clear();
                }
                "hint" => {
                    if let Some(result) = search(&game).map(|review| review.best)
                        && let Some(mv) = result
                            .variation
                            .first()
                            .and_then(|mv| legal_uci(&game.board, mv))
                    {
                        out(format!(
                            "Hint: {}",
                            SanPlus::from_move(game.board.clone(), mv)
                        ));
                    }
                }
                "save" => {
                    let path = value.trim().trim_matches('"');
                    let path = if path.is_empty() {
                        &save
                    } else {
                        Path::new(path)
                    };
                    save_pgn(&game, side, path)?;
                    out(format!("Saved: {}", path.display()));
                }
                _ => {
                    if let Some(mv) = legal_uci(&game.board, text)
                        .or_else(|| text.parse::<SanPlus>().ok()?.san.to_move(&game.board).ok())
                    {
                        game.push(mv);
                    } else {
                        out("Invalid move");
                    }
                }
            }
            continue;
        } else {
            let reply = search(&game).map(|review| review.best).and_then(|result| {
                result
                    .variation
                    .first()
                    .and_then(|text| legal_uci(&game.board, text))
            });
            reply.ok_or("engine did not return a legal move")?
        };
        out(move_json(&game.board, next));
        game.push(next);
        save_pgn(&game, side, &save)?;
    }
    save_pgn(&game, side, &save)?;
    Ok(())
}
