use std::{collections::BTreeMap, fs, io::Read, ops::ControlFlow, path::Path, time::Duration};

use chrono::{Datelike, Local};
use pgn_reader::{RawTag, Reader, SanPlus, Visitor};
use reqwest::{Url, blocking::Client, redirect::Policy};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shakmaty::{Chess, Color, EnPassantMode, Move, Position};

use crate::position::{Game, fen, legal_uci, repetition_key, uci};

pub const MAX_PGN: usize = 32 * 1024 * 1024;
type Failure = Box<dyn std::error::Error>;

pub fn hints(database: &Path, board: &Chess) -> BTreeMap<String, f64> {
    let rows = || -> rusqlite::Result<_> {
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(Duration::from_millis(40))?;
        let mut query = connection.prepare(
            "SELECT move, games, wins, draws FROM moves WHERE position = ? AND games > 0",
        )?;
        query
            .query_map([repetition_key(board)], |row| {
                let mv: String = row.get(0)?;
                let games: f64 = row.get(1)?;
                let wins: f64 = row.get(2)?;
                let draws: f64 = row.get(3)?;
                Ok((
                    mv,
                    (games + 1.0).log2() * (wins + draws * 0.5 + 1.0) / (games + 2.0),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
    };
    rows()
        .unwrap_or_default()
        .into_iter()
        .filter(|(mv, weight)| weight.is_finite() && legal_uci(board, mv).is_some())
        .collect()
}

pub enum Import {
    File(String),
    Remote(Url),
}

fn provider(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && matches!(
            url.host_str(),
            Some("lichess.org" | "www.lichess.org" | "api.chess.com")
        )
}

fn username(value: &str) -> bool {
    (1..=40).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

impl Import {
    pub fn from_request(data: &Value) -> Result<Self, &'static str> {
        let source = data["source"].as_str().ok_or("import_source")?;
        match data["kind"].as_str().unwrap_or("lichess") {
            "file" if source.len() <= MAX_PGN => return Ok(Self::File(source.to_owned())),
            "file" => return Err("too_large"),
            "chesscom" if username(source) => {
                let year = data["year"].as_i64().ok_or("import_source")?;
                let month = data["month"].as_u64().ok_or("import_source")?;
                if !(2000..=i64::from(Local::now().year())).contains(&year)
                    || !(1..=12).contains(&month)
                {
                    return Err("import_source");
                }
                return Url::parse(&format!(
                    "https://api.chess.com/pub/player/{source}/games/{year}/{month:02}/pgn"
                ))
                .map(Self::Remote)
                .map_err(|_| "import_source");
            }
            "chesscom" => return Err("import_source"),
            _ => {}
        }
        if username(source) {
            return Self::lichess(source, 50);
        }
        let mut url = Url::parse(source).map_err(|_| "import_source")?;
        if !provider(&url) {
            return Err("import_source");
        }
        if matches!(url.host_str(), Some("lichess.org" | "www.lichess.org")) {
            let mut segments = url.path_segments().ok_or("import_source")?;
            let first = segments.next().unwrap_or_default();
            let id = if first == "game" {
                segments.next().unwrap_or_default()
            } else {
                first
            };
            if matches!(id.len(), 8 | 12) && id.bytes().all(|c| c.is_ascii_alphanumeric()) {
                url = Url::parse(&format!(
                    "https://lichess.org/game/export/{}?clocks=false&evals=false",
                    &id[..8]
                ))
                .map_err(|_| "import_source")?;
            }
        }
        Ok(Self::Remote(url))
    }

    pub fn lichess(source: &str, count: u32) -> Result<Self, &'static str> {
        if !username(source) || !(1..=5000).contains(&count) {
            return Err("import_source");
        }
        Url::parse(&format!("https://lichess.org/api/games/user/{source}?max={count}&perfType=blitz,rapid,classical&moves=true&tags=true&clocks=false&evals=false&ongoing=false"))
            .map(Self::Remote)
            .map_err(|_| "import_source")
    }

    fn read(self) -> Result<(Vec<u8>, String), Failure> {
        match self {
            Self::File(text) => Ok((text.into_bytes(), "Web PGN upload".to_owned())),
            Self::Remote(url) => {
                let client = Client::builder()
                    .user_agent("jellyfish/1.3.1 (public PGN import)")
                    .timeout(Duration::from_secs(30))
                    .redirect(Policy::custom(|attempt| {
                        if attempt.previous().len() < 5 && provider(attempt.url()) {
                            attempt.follow()
                        } else {
                            attempt.error("unsupported PGN redirect")
                        }
                    }))
                    .build()?;
                let response = client
                    .get(url.clone())
                    .header("Accept", "application/x-chess-pgn, text/plain;q=0.9")
                    .send()?
                    .error_for_status()?;
                let mut bytes = Vec::new();
                response.take(MAX_PGN as u64 + 1).read_to_end(&mut bytes)?;
                if bytes.len() > MAX_PGN {
                    return Err("PGN too large".into());
                }
                Ok((bytes, url.to_string()))
            }
        }
    }
}

#[derive(Default)]
struct Tags {
    fen: Option<String>,
    result: Option<String>,
    unsupported: bool,
    ratings: [Option<u32>; 2],
}

struct Line {
    initial: Chess,
    board: Chess,
    moves: Vec<Move>,
    result: String,
}

struct Validate {
    minimum_rating: u32,
    filtered: bool,
}
impl Visitor for Validate {
    type Tags = Tags;
    type Movetext = Line;
    type Output = Option<Line>;

    fn begin_tags(&mut self) -> ControlFlow<Self::Output, Tags> {
        self.filtered = false;
        ControlFlow::Continue(Tags::default())
    }
    fn tag(
        &mut self,
        tags: &mut Tags,
        name: &[u8],
        value: RawTag<'_>,
    ) -> ControlFlow<Self::Output> {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        match name {
            b"FEN" => tags.fen = Some(value),
            b"Result" => tags.result = Some(value),
            b"WhiteElo" => tags.ratings[0] = value.parse().ok(),
            b"BlackElo" => tags.ratings[1] = value.parse().ok(),
            b"Variant"
                if !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "standard" | "chess" | "normal"
                ) =>
            {
                tags.unsupported = true
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
    fn begin_movetext(&mut self, tags: Tags) -> ControlFlow<Self::Output, Line> {
        if tags.unsupported {
            return ControlFlow::Break(None);
        }
        if self.minimum_rating != 0
            && tags
                .ratings
                .iter()
                .any(|rating| rating.unwrap_or(0) < self.minimum_rating)
        {
            self.filtered = true;
            return ControlFlow::Break(None);
        }
        let game = match Game::from_json(
            json!({"fen": tags.fen.as_deref().unwrap_or("startpos")})
                .as_object()
                .unwrap(),
        ) {
            Ok(game) => game,
            Err(_) => return ControlFlow::Break(None),
        };
        ControlFlow::Continue(Line {
            initial: game.board.clone(),
            board: game.board,
            moves: Vec::new(),
            result: tags.result.unwrap_or_else(|| "*".to_owned()),
        })
    }
    fn san(&mut self, line: &mut Line, san: SanPlus) -> ControlFlow<Self::Output> {
        if line.moves.len() >= 2000 {
            return ControlFlow::Break(None);
        }
        let Ok(mv) = san.san.to_move(&line.board) else {
            return ControlFlow::Break(None);
        };
        line.moves.push(mv);
        line.board.play_unchecked(mv);
        ControlFlow::Continue(())
    }
    fn outcome(
        &mut self,
        line: &mut Line,
        outcome: shakmaty::Outcome,
    ) -> ControlFlow<Self::Output> {
        if line.result == "*" {
            line.result = outcome.to_string();
        }
        ControlFlow::Continue(())
    }
    fn end_game(&mut self, line: Line) -> Self::Output {
        (!line.moves.is_empty()).then_some(line)
    }
}

pub fn import_with(
    database: &Path,
    input: Import,
    max_games: u32,
    plies: usize,
    minimum_rating: u32,
    save_pgn: Option<&Path>,
) -> Result<Value, Failure> {
    let (bytes, source) = input.read()?;
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    if let Some(parent) = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut connection = Connection::open(database)?;
    connection.busy_timeout(Duration::from_secs(10))?;
    connection.execute_batch("CREATE TABLE IF NOT EXISTS games(fingerprint TEXT PRIMARY KEY, source TEXT NOT NULL, result TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS moves(position TEXT NOT NULL, move TEXT NOT NULL, games INTEGER NOT NULL DEFAULT 0,
        wins INTEGER NOT NULL DEFAULT 0, draws INTEGER NOT NULL DEFAULT 0, losses INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(position,move));")?;
    let tx = connection.transaction()?;
    let mut reader = Reader::new(bytes);
    let (mut added, mut duplicates, mut skipped, mut filtered) = (0, 0, 0, 0);
    let mut validator = Validate {
        minimum_rating,
        filtered: false,
    };
    for _ in 0..max_games {
        let Some(game) = reader.read_game(&mut validator)? else {
            break;
        };
        let Some(mut line) = game else {
            if validator.filtered {
                filtered += 1;
            } else {
                skipped += 1;
            }
            continue;
        };
        let game_moves = line
            .moves
            .iter()
            .copied()
            .map(uci)
            .collect::<Vec<_>>()
            .join(" ");
        let identity = format!(
            "{}|{}|{}",
            fen(&line.initial, EnPassantMode::Legal),
            game_moves,
            line.result
        );
        let fingerprint = format!("{:x}", Sha256::digest(identity));
        if tx.execute(
            "INSERT OR IGNORE INTO games(fingerprint,source,result) VALUES (?1,?2,?3)",
            params![fingerprint, &source, &line.result],
        )? == 0
        {
            duplicates += 1;
            continue;
        }
        added += 1;
        for mv in line.moves.into_iter().take(plies) {
            let won = if line.initial.turn() == Color::White {
                "1-0"
            } else {
                "0-1"
            };
            let lost = if won == "1-0" { "0-1" } else { "1-0" };
            tx.execute("INSERT INTO moves(position,move,games,wins,draws,losses) VALUES (?1,?2,1,?3,?4,?5)
                ON CONFLICT(position,move) DO UPDATE SET games=games+1,wins=wins+excluded.wins,draws=draws+excluded.draws,losses=losses+excluded.losses",
                params![repetition_key(&line.initial), uci(mv), line.result == won, line.result == "1/2-1/2", line.result == lost])?;
            line.initial.play_unchecked(mv);
        }
    }
    if added + duplicates + filtered == 0 {
        return Err("no valid PGN games".into());
    }
    tx.commit()?;
    if let Some(path) = save_pgn {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, bytes)?;
    }
    let mut report =
        json!({"status":"done","added":added,"duplicates":duplicates,"skipped":skipped});
    if minimum_rating != 0 {
        report["filtered"] = json!(filtered);
    }
    Ok(report)
}
