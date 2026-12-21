// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shakmaty::{
    CastlingMode, Chess, Color, EnPassantMode, Move, Position, Role, Square, fen::Fen,
    san::SanPlus, uci::UciMove,
};

#[derive(Clone)]
pub struct Game {
    pub board: Chess,
    pub root_fen: String,
    pub history: String,
    repetitions: HashMap<String, u16>,
}

pub fn color(color: Color) -> &'static str {
    match color {
        Color::White => "white",
        Color::Black => "black",
    }
}

pub fn fen(board: &Chess, mode: EnPassantMode) -> String {
    Fen::from_position(board, mode).to_string()
}

pub fn uci(mv: Move) -> String {
    UciMove::from_standard(mv).to_string()
}

pub fn legal_uci(board: &Chess, text: &str) -> Option<Move> {
    text.parse::<UciMove>().ok()?.to_move(board).ok()
}

pub fn move_json(board: &Chess, mv: Move) -> Value {
    json!({"uci": uci(mv), "san": SanPlus::from_move(board.clone(), mv).to_string()})
}

pub fn repetition_key(board: &Chess) -> String {
    let mut notation = fen(board, EnPassantMode::Legal);
    if let Some((index, _)) = notation.rmatch_indices(' ').nth(1) {
        notation.truncate(index);
    }
    notation
}

impl Game {
    pub fn from_json(data: &serde_json::Map<String, Value>) -> Result<Self, String> {
        let board = match data.get("fen") {
            None => Chess::default(),
            Some(Value::String(text)) if text == "startpos" => Chess::default(),
            Some(Value::String(text))
                if text.len() <= 160 && text.split_whitespace().count() == 6 =>
            {
                text.parse::<Fen>()
                    .ok()
                    .and_then(|fen| fen.into_position(CastlingMode::Standard).ok())
                    .ok_or("fen is not a valid standard chess position.")?
            }
            _ => return Err("fen must be 'startpos' or a six-field FEN string.".into()),
        };
        if board.fullmoves().get() > 32000 || board.halfmoves() > 255 {
            return Err("FEN move counters exceed the engine's supported range.".into());
        }
        let moves = match data.get("moves") {
            None => &[][..],
            Some(Value::Array(moves)) if moves.len() <= 512 => moves,
            _ => return Err("moves must be a list of at most 512 SAN or UCI strings.".into()),
        };
        let root_fen = fen(&board, EnPassantMode::Always);
        let mut game = Self {
            root_fen,
            board,
            history: String::new(),
            repetitions: HashMap::new(),
        };
        game.record();
        for (index, item) in moves.iter().enumerate() {
            let text = item
                .as_str()
                .filter(|text| text.len() <= 32)
                .ok_or_else(|| {
                    format!("moves[{index}] must be a SAN or UCI string of at most 32 characters.")
                })?
                .trim();
            if game.outcome(false).is_some() {
                return Err(format!("moves[{index}] follows a completed game."));
            }
            let mv = legal_uci(&game.board, text)
                .or_else(|| {
                    let san = text.replace('0', "O").parse::<SanPlus>().ok()?;
                    san.san.to_move(&game.board).ok()
                })
                .ok_or_else(|| format!("moves[{index}] is not a legal move in that position."))?;
            game.push(mv);
        }
        Ok(game)
    }

    fn record(&mut self) {
        *self
            .repetitions
            .entry(repetition_key(&self.board))
            .or_default() += 1;
    }

    pub fn push(&mut self, mv: Move) {
        if !self.history.is_empty() {
            self.history.push(' ');
        }
        self.history.push_str(&uci(mv));
        if self.board.is_irreversible(mv) {
            self.repetitions.clear();
        }
        self.board.play_unchecked(mv);
        self.record();
    }

    pub fn memory_key(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(repetition_key(&self.board).as_bytes());
        digest.update(self.board.halfmoves().to_le_bytes());
        let mut history: Vec<_> = self.repetitions.iter().collect();
        history.sort_unstable_by_key(|(position, _)| *position);
        for (position, count) in history {
            digest.update((position.len() as u64).to_le_bytes());
            digest.update(position.as_bytes());
            digest.update(count.to_le_bytes());
        }
        digest.finalize().into()
    }

    pub fn outcome(&self, claim: bool) -> Option<(&'static str, &'static str)> {
        let board = &self.board;
        let moves = board.legal_moves();
        let drawn = |reason| Some(("1/2-1/2", reason));
        if moves.is_empty() && board.is_check() {
            return Some((
                if board.turn() == Color::White {
                    "0-1"
                } else {
                    "1-0"
                },
                "checkmate",
            ));
        }
        if board.is_insufficient_material() {
            return drawn("insufficient_material");
        }
        if moves.is_empty() {
            return drawn("stalemate");
        }
        if board.halfmoves() >= 150 {
            return drawn("seventyfive_moves");
        }
        if !self.history.is_empty() {
            let count = self
                .repetitions
                .get(&repetition_key(board))
                .copied()
                .unwrap_or(0);
            if count >= 5 {
                return drawn("fivefold_repetition");
            }
            if claim && count >= 3 && board.halfmoves() < 99 {
                return drawn("threefold_repetition");
            }
        }
        if claim
            && (board.halfmoves() >= 100
                || board.halfmoves() == 99
                    && moves.iter().any(|&mv| {
                        let mut next = board.clone();
                        next.play_unchecked(mv);
                        next.halfmoves() >= 100 && !next.legal_moves().is_empty()
                    }))
        {
            return drawn("fifty_moves");
        }
        if claim
            && self.repetitions.values().any(|&count| count >= 2)
            && (self
                .repetitions
                .get(&repetition_key(board))
                .copied()
                .unwrap_or(0)
                >= 3
                || moves.iter().any(|&mv| {
                    let mut next = board.clone();
                    next.play_unchecked(mv);
                    self.repetitions
                        .get(&repetition_key(&next))
                        .copied()
                        .unwrap_or(0)
                        >= 2
                }))
        {
            return drawn("threefold_repetition");
        }
        None
    }
}

const GOALS: [(&str, &str); 8] = [
    (
        "block_passed_pawn",
        "Block an advanced opposing passed pawn.",
    ),
    (
        "advance_passed_pawn",
        "Advance a passed pawn toward promotion.",
    ),
    (
        "develop",
        "Develop minor pieces, occupy the center, or castle.",
    ),
    (
        "knight_outpost",
        "Occupy a stable, pawn-supported knight outpost.",
    ),
    ("open_file", "Move a rook onto an open or semi-open file."),
    ("improve_activity", "Improve the placement of a piece."),
    (
        "tactics",
        "Resolve an immediate check or calculate a promotion.",
    ),
    ("none", "Evaluate the legal continuations."),
];

pub struct Plan {
    pub goal: usize,
    pub candidates: Vec<(Move, i32)>,
}

impl Plan {
    pub fn json(&self, board: &Chess) -> Value {
        let (goal, description) = GOALS[self.goal];
        let candidates: Vec<_> = self
            .candidates
            .iter()
            .take(5)
            .map(|&(mv, _)| move_json(board, mv))
            .collect();
        json!({"goal": goal, "description": description, "candidates": candidates})
    }

    pub fn hints(&self) -> String {
        self.candidates
            .iter()
            .map(|&(mv, weight)| format!("{}:{:.3}", uci(mv), weight as f64 / 1000.0))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn relative(square: Square, side: Color) -> i32 {
    (square as i32) ^ if side == Color::White { 0 } else { 56 }
}

fn piece_square(role: Role, square: i32, late: bool) -> i32 {
    let file = square % 8;
    let rank = square / 8;
    let center = 7 - ((2 * file - 7).abs() + (2 * rank - 7).abs()) / 2;
    match (role, late) {
        (Role::Pawn, false) => rank * 7 + center * 5,
        (Role::Pawn, true) => rank * 12 + center * 3,
        (Role::Knight, false) => center * 14 - if rank == 0 { 12 } else { 0 },
        (Role::Knight, true) => center * 10,
        (Role::Bishop, false) => center * 7 + rank * 2,
        (Role::Bishop, true) => center * 7,
        (Role::Rook, false) => (if rank == 6 { 20 } else { 0 }) + center * 2,
        (Role::Rook, true) => center * 4,
        (Role::Queen, false) => center * 3 - rank * 2,
        (Role::Queen, true) => center * 6,
        (Role::King, false) => {
            (if rank == 0 && [1, 2, 6].contains(&file) {
                28
            } else {
                0
            }) - center * 10
                - rank * 8
        }
        (Role::King, true) => center * 14,
    }
}

pub fn plan(board: &Chess) -> Plan {
    let moves = board.legal_moves();
    if board.is_check() || moves.iter().any(|mv| mv.promotion().is_some()) {
        return Plan {
            goal: 6,
            candidates: Vec::new(),
        };
    }
    let side = board.turn();
    let position = board.board();
    let late = position.occupied().count() <= 12;
    let ours: Vec<_> = position
        .pawns()
        .into_iter()
        .filter(|&sq| position.piece_at(sq).is_some_and(|p| p.color == side))
        .map(|sq| relative(sq, side))
        .collect();
    let theirs: Vec<_> = position
        .pawns()
        .into_iter()
        .filter(|&sq| position.piece_at(sq).is_some_and(|p| p.color != side))
        .map(|sq| relative(sq, side))
        .collect();
    let opening = board.fullmoves().get() <= 12
        && (position.knights() | position.bishops())
            .into_iter()
            .filter(|&sq| {
                relative(sq, side) < 8 && position.piece_at(sq).is_some_and(|p| p.color == side)
            })
            .count()
            >= 2;
    let mut groups: [Vec<(Move, i32)>; 6] = Default::default();
    for mv in moves.into_iter().filter(|mv| !mv.is_capture()) {
        let UciMove::Normal { from, to, .. } = UciMove::from_standard(mv) else {
            continue;
        };
        let role = mv.role();
        let from = relative(from, side);
        let to = relative(to, side);
        let rank = to / 8;
        let file = to % 8;
        let gain = piece_square(role, to, late) - piece_square(role, from, late);
        if gain > 0 {
            groups[5].push((mv, gain));
        }
        if let Some(pawn) = theirs.iter().copied().find(|&pawn| {
            pawn - 8 == to
                && pawn / 8 <= 2
                && !ours
                    .iter()
                    .any(|&other| other / 8 < pawn / 8 && (other % 8 - file).abs() <= 1)
        }) {
            groups[0].push((mv, 250 + 30 * (7 - pawn / 8)));
        }
        if role == Role::Pawn
            && late
            && from / 8 >= 3
            && !theirs
                .iter()
                .any(|&pawn| pawn / 8 > from / 8 && (pawn % 8 - from % 8).abs() <= 1)
        {
            groups[1].push((mv, 220 + 25 * rank));
        }
        if opening {
            if mv.is_castle() {
                groups[2].push((mv, 300));
            } else if from < 8 && matches!(role, Role::Knight | Role::Bishop)
                || role == Role::Pawn && (3..=4).contains(&file) && (3..=4).contains(&rank)
            {
                groups[2].push((mv, 160 + gain.max(0)));
            }
        }
        if role == Role::Knight
            && (3..=5).contains(&rank)
            && ours
                .iter()
                .any(|&pawn| pawn / 8 + 1 == rank && (pawn % 8 - file).abs() == 1)
            && !theirs
                .iter()
                .any(|&pawn| pawn / 8 > rank && (pawn % 8 - file).abs() == 1)
        {
            groups[3].push((mv, 200 + gain.max(0)));
        }
        if role == Role::Rook && from % 8 != file && !ours.iter().any(|&pawn| pawn % 8 == file) {
            groups[4].push((
                mv,
                if theirs.iter().any(|&pawn| pawn % 8 == file) {
                    120
                } else {
                    185
                },
            ));
        }
    }
    for (goal, mut candidates) in groups.into_iter().enumerate() {
        if !candidates.is_empty() {
            candidates.sort_by_cached_key(|&(mv, priority)| (-priority, uci(mv)));
            return Plan { goal, candidates };
        }
    }
    Plan {
        goal: 7,
        candidates: Vec::new(),
    }
}

pub fn soft_time(board: &Chess, cap: f64) -> f64 {
    let (_, factor) = time_policy(board);
    if factor == 0.0 {
        cap.min(0.01)
    } else {
        cap * factor
    }
}

pub fn time_policy(board: &Chess) -> (&'static str, f64) {
    let moves = board.legal_moves();
    if moves.len() <= 1 {
        return ("forced", 0.0);
    }
    let captures = moves.iter().filter(|mv| mv.is_capture()).count();
    let position = board.board();
    let side = board.turn();
    let exposed = (position.rooks() | position.queens())
        .into_iter()
        .any(|sq| {
            position
                .piece_at(sq)
                .is_some_and(|piece| piece.color == side)
                && position.attacks_to(sq, !side, position.occupied()).any()
                && position
                    .attacks_to(sq, side, position.occupied())
                    .is_empty()
        });
    if board.is_check() {
        ("check", 0.98)
    } else if moves.iter().any(|mv| mv.promotion().is_some()) {
        ("promotion", 0.95)
    } else if captures >= 3 || exposed {
        ("tactical", 0.92)
    } else if position.occupied().count() <= 10 {
        ("endgame", 0.72)
    } else if board.fullmoves().get() <= 8 && captures == 0 {
        ("opening", 0.30)
    } else {
        ("balanced", 0.55)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(data: Value) -> Game {
        Game::from_json(data.as_object().unwrap()).unwrap()
    }

    #[test]
    fn legal_move_log_accepts_san_and_uci_and_preserves_repetition() {
        let board = game(json!({"moves": ["Nf3", "g8f6", "Ng1", "f6g8", "Nf3", "Nf6", "Ng1"]}));
        assert_eq!(
            board.outcome(true),
            Some(("1/2-1/2", "threefold_repetition"))
        );
        assert_eq!(board.outcome(false), None);
        assert_eq!(board.history, "g1f3 g8f6 f3g1 f6g8 g1f3 g8f6 f3g1");
    }

    #[test]
    fn passed_pawn_plan_and_moves_work_for_both_sides() {
        for (fen, expected) in [
            ("7k/8/8/4P3/8/8/8/K7 w - - 0 25", "e5e6"),
            ("k7/8/8/8/4p3/8/8/7K b - - 0 25", "e4e3"),
        ] {
            let game = game(json!({"fen":fen}));
            let objective = plan(&game.board);
            assert_eq!(GOALS[objective.goal].0, "advance_passed_pawn");
            assert_eq!(uci(objective.candidates[0].0), expected);
        }
    }

    #[test]
    fn memory_key_respects_repetition_history_and_irreversible_moves() {
        let a = game(json!({"moves":["Nf3","Nf6","Nc3","Nc6"]}));
        let b = game(json!({"moves":["Nc3","Nc6","Nf3","Nf6"]}));
        assert_eq!(a.board, b.board);
        assert_ne!(a.memory_key(), b.memory_key());
        let mut a = a;
        let mut b = b;
        for game in [&mut a, &mut b] {
            game.push(legal_uci(&game.board, "e2e4").unwrap());
        }
        assert_eq!(a.memory_key(), b.memory_key());
        let repeated = game(json!({"moves":["Nf3","Nf6","Ng1","Ng8"]}));
        let from_fen = game(json!({"fen":fen(&repeated.board, EnPassantMode::Legal)}));
        assert_ne!(repeated.memory_key(), from_fen.memory_key());
    }

    #[test]
    fn checkmate_has_priority_over_the_move_clock() {
        let game = game(json!({"fen":"7k/6Q1/6K1/8/8/8/8/8 b - - 150 1"}));
        assert_eq!(game.outcome(true), Some(("1-0", "checkmate")));
    }
}
