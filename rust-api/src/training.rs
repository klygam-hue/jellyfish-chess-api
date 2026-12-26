use std::path::Path;

use serde_json::json;
use shakmaty::{Color, EnPassantMode, Move, Position};

use crate::{
    engine::{Engine, Limits, Search},
    model::{self, Weights},
    position::{Game, fen, legal_uci},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const SCALE: f64 = 220.0;
const TRAINING_OPENINGS: &[&str] = &[
    "e4 e5 Nf3 Nc6 Bc4 Bc5",
    "e4 c5 Nf3 Nc6 d4 cxd4",
    "d4 d5 c4 dxc4 Nf3 Nf6",
    "d4 Nf6 c4 e6 Nc3 Bb4",
    "c4 e5 Nc3 Nf6 g3 d5",
    "Nf3 d5 g3 c5 Bg2 Nc6",
    "e4 e6 d4 d5 e5 c5",
    "e4 c6 d4 d5 Nc3 dxe4",
    "d4 Nf6 c4 g6 Nc3 d5",
    "d4 f5 g3 Nf6 Bg2 g6",
    "e4 d6 d4 Nf6 Nc3 g6",
    "b3 e5 Bb2 Nc6 e3 d5",
];
const MATCH_OPENINGS: &[&str] = &[
    "e4 e5 Nf3 Nc6 Bb5 a6",
    "e4 e5 Nf3 Nf6 Nxe5 d6",
    "e4 e5 Nc3 Nf6 f4 d5",
    "e4 e5 f4 exf4 Nf3 g5",
    "e4 e5 Nf3 Nc6 d4 exd4",
    "e4 c5 Nc3 Nc6 f4 g6",
    "e4 c5 Nf3 d6 d4 cxd4",
    "e4 c5 c3 Nf6 e5 Nd5",
    "e4 c6 d4 d5 e5 Bf5",
    "e4 e6 d4 d5 Nc3 Bb4",
    "e4 d5 exd5 Qxd5 Nc3 Qa5",
    "e4 Nf6 e5 Nd5 d4 d6",
    "d4 d5 c4 e6 Nc3 Nf6",
    "d4 d5 c4 c6 Nf3 Nf6",
    "d4 d5 Nf3 Nf6 Bf4 c5",
    "d4 Nf6 c4 g6 Nc3 Bg7",
    "d4 Nf6 c4 c5 d5 e6",
    "d4 Nf6 c4 e6 Nf3 b6",
    "d4 Nf6 Bg5 Ne4 Bf4 d5",
    "c4 c5 Nc3 Nc6 g3 g6",
    "c4 Nf6 Nc3 e6 e4 d5",
    "Nf3 Nf6 g3 g6 Bg2 Bg7",
    "Nf3 d5 c4 d4 e3 Nc6",
    "g3 d5 Bg2 e5 d3 Nc6",
];

struct Settings {
    games: usize,
    pairs: usize,
    nodes: u64,
    plies: usize,
    rounds: usize,
    seed: u64,
}

struct Sample {
    base: i32,
    features: Weights,
    target: f64,
    side: Color,
}

fn start(opening: &str) -> Result<Game> {
    Ok(Game::from_json(
        json!({"moves": opening.split_whitespace().collect::<Vec<_>>()} )
            .as_object()
            .unwrap(),
    )?)
}

fn probability(value: f64) -> f64 {
    1.0 / (1.0 + (-value / SCALE).exp())
}

fn search(engine: &Engine, game: &Game, nodes: u64, roots: &str) -> Result<(Search, Move)> {
    let result = engine
        .run(
            &game.root_fen,
            &game.history,
            "",
            Limits {
                cap: 0.0,
                soft: 0.0,
                depth: 0,
                nodes,
                roots,
                hash_mb: 8,
                threads: 1,
            },
            None,
        )
        .ok_or("self-play search failed")?;
    let mv = result
        .variation
        .first()
        .and_then(|mv| legal_uci(&game.board, mv))
        .ok_or("self-play returned an illegal move")?;
    Ok((result, mv))
}

fn score(game: &Game) -> Option<f64> {
    game.outcome(true).map(|(result, _)| match result {
        "1-0" => 1.0,
        "0-1" => 0.0,
        _ => 0.5,
    })
}

fn play(
    mut game: Game,
    engines: [&Engine; 2],
    settings: &Settings,
    mut exploration: Option<u64>,
) -> Result<(Option<f64>, Vec<Sample>)> {
    engines[0].clear();
    if !std::ptr::eq(engines[0], engines[1]) {
        engines[1].clear();
    }
    let mut samples = Vec::new();
    let mut result = None;
    for ply in 0..settings.plies {
        result = score(&game);
        if result.is_some() {
            break;
        }
        let side = game.board.turn();
        let engine = engines[usize::from(side == Color::Black)];
        let (analysis, mut mv) = search(engine, &game, settings.nodes, "")?;
        if let Some(seed) = exploration.as_mut() {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            if ply < 8 && *seed >> 61 == 0 {
                let roots = game
                    .board
                    .legal_moves()
                    .iter()
                    .filter(|&&other| other != mv)
                    .map(|&other| crate::position::uci(other))
                    .collect::<Vec<_>>()
                    .join(" ");
                if !roots.is_empty() {
                    let (other, alternate) = search(engine, &game, settings.nodes, &roots)?;
                    if other.score >= analysis.score - 60 {
                        mv = alternate;
                    }
                }
            }
            if ply >= 6
                && ply % 3 != 0
                && !game.board.is_check()
                && !mv.is_capture()
                && mv.promotion().is_none()
                && analysis.depth > 0
                && analysis.score.abs() < 800
            {
                let (base, features) = engine
                    .evaluation_features(&fen(&game.board, EnPassantMode::Legal))
                    .ok_or("could not extract evaluation features")?;
                if base.abs() < 800 {
                    samples.push(Sample {
                        base,
                        features,
                        side,
                        target: probability(f64::from(analysis.score)),
                    });
                }
            }
        }
        game.push(mv);
    }
    let result = result.or_else(|| score(&game));
    if let Some(white_score) = result {
        for sample in &mut samples {
            let outcome = if sample.side == Color::White {
                white_score
            } else {
                1.0 - white_score
            };
            sample.target = sample.target * 0.75 + outcome * 0.25;
        }
    }
    Ok((result, samples))
}

fn loss(samples: &[Sample], baseline: Weights, weights: Weights) -> f64 {
    let likelihood = samples
        .iter()
        .map(|sample| {
            let shift: f64 = sample
                .features
                .iter()
                .zip(weights)
                .map(|(&feature, weight)| f64::from(feature) * f64::from(weight) / 2400.0)
                .sum();
            let logit = (f64::from(sample.base) + shift) / SCALE;
            logit.exp().ln_1p() - sample.target * logit
        })
        .sum::<f64>()
        / samples.len() as f64;
    likelihood
        + 0.000002
            * weights
                .iter()
                .zip(baseline)
                .map(|(&weight, initial)| f64::from((weight - initial).pow(2)))
                .sum::<f64>()
}

fn fit(samples: &[Sample], baseline: Weights) -> Weights {
    let mut weights = baseline;
    let mut best = loss(samples, baseline, weights);
    for step in [8, 4, 2, 1] {
        for _ in 0..4 {
            for i in 0..model::COUNT {
                let original = weights;
                for delta in [-step, step] {
                    let mut trial = original;
                    trial[i] = (trial[i] + delta).clamp(-40, 40);
                    let value = loss(samples, baseline, trial);
                    if value < best {
                        best = value;
                        weights = trial;
                    }
                }
            }
        }
    }
    weights
}

fn sign_test(won: usize, lost: usize) -> f64 {
    let count = won + lost;
    let mut probability = 2.0_f64.powi(-(count as i32));
    let mut tail = 0.0;
    for successes in 0..=count {
        if successes >= won {
            tail += probability;
        }
        probability *= (count - successes) as f64 / (successes + 1) as f64;
    }
    tail
}

#[derive(Default)]
struct Match {
    wins: usize,
    draws: usize,
    losses: usize,
    unfinished: usize,
    complete_pairs: usize,
    pairs_won: usize,
    pairs_lost: usize,
}

impl Match {
    fn add_pair(&mut self, white: Option<f64>, black: Option<f64>) {
        for result in [white, black] {
            match result {
                Some(1.0) => self.wins += 1,
                Some(0.0) => self.losses += 1,
                Some(_) => self.draws += 1,
                None => self.unfinished += 1,
            }
        }
        if let (Some(white), Some(black)) = (white, black) {
            self.complete_pairs += 1;
            match (white + black).partial_cmp(&1.0).unwrap() {
                std::cmp::Ordering::Greater => self.pairs_won += 1,
                std::cmp::Ordering::Less => self.pairs_lost += 1,
                std::cmp::Ordering::Equal => {}
            }
        }
    }
}

pub fn run(native: &Path, mut args: impl Iterator<Item = String>) -> Result<()> {
    let mut settings = Settings {
        games: 24,
        pairs: 24,
        nodes: 20_000,
        plies: 220,
        rounds: 1,
        seed: 1,
    };
    while let Some(flag) = args.next() {
        if flag == "--help" || flag == "-h" {
            println!(
                "Usage: jellyfish-api train [--games 4-256] [--pairs 6-24] [--nodes 1000-2000000] [--max-plies 40-480] [--rounds 1-100] [--seed N]"
            );
            return Ok(());
        }
        let raw = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--games" => settings.games = raw.parse()?,
            "--pairs" => settings.pairs = raw.parse()?,
            "--nodes" => settings.nodes = raw.parse()?,
            "--max-plies" => settings.plies = raw.parse()?,
            "--rounds" => settings.rounds = raw.parse()?,
            "--seed" => settings.seed = raw.parse()?,
            _ => return Err(format!("unknown training option: {flag}").into()),
        }
    }
    if !(4..=256).contains(&settings.games)
        || !(6..=MATCH_OPENINGS.len()).contains(&settings.pairs)
        || !(1000..=2_000_000).contains(&settings.nodes)
        || !(40..=480).contains(&settings.plies)
        || !(1..=100).contains(&settings.rounds)
    {
        return Err("training settings out of range; see train --help".into());
    }
    let native = native.canonicalize()?;
    let database = model::path(&native);
    let training = TRAINING_OPENINGS
        .iter()
        .map(|opening| start(opening))
        .collect::<Result<Vec<_>>>()?;
    let matches = MATCH_OPENINGS
        .iter()
        .map(|opening| start(opening))
        .collect::<Result<Vec<_>>>()?;
    for round in 0..settings.rounds {
        let baseline = model::load(&database)?;
        let teacher = Engine::for_training(&native, baseline)?;
        let mut samples = Vec::new();
        let mut finished = 0;
        for game in 0..settings.games {
            let seed = settings
                .seed
                .wrapping_add((round * settings.games + game) as u64);
            let opening = &training[seed as usize % training.len()];
            let (result, positions) =
                play(opening.clone(), [&teacher, &teacher], &settings, Some(seed))?;
            samples.extend(positions);
            finished += usize::from(result.is_some());
            if (game + 1) % 8 == 0 || game + 1 == settings.games {
                eprintln!(
                    "Round {}: {} of {} self-play games, {} positions",
                    round + 1,
                    game + 1,
                    settings.games,
                    samples.len()
                );
            }
        }
        if samples.len() < 32 {
            return Err("self-play yielded fewer than 32 usable positions; increase training games or the ply budget".into());
        }
        let candidate = fit(&samples, baseline);
        let mut arena = Match::default();
        if candidate != baseline {
            let challenger = Engine::for_training(&native, candidate)?;
            for pair in 0..settings.pairs {
                let opening =
                    &matches[(settings.seed as usize).wrapping_add(round + pair) % matches.len()];
                let (white, _) = play(opening.clone(), [&challenger, &teacher], &settings, None)?;
                let (black, _) = play(opening.clone(), [&teacher, &challenger], &settings, None)?;
                arena.add_pair(white, black.map(|score| 1.0 - score));
                if (pair + 1) % 4 == 0 || pair + 1 == settings.pairs {
                    eprintln!(
                        "Round {}: {} of {} match pairs, {} wins, {} draws, {} losses, {} unfinished",
                        round + 1,
                        pair + 1,
                        settings.pairs,
                        arena.wins,
                        arena.draws,
                        arena.losses,
                        arena.unfinished
                    );
                }
            }
        }
        let p = sign_test(arena.pairs_won, arena.pairs_lost);
        let decisive = arena.wins + arena.draws + arena.losses;
        let points = (arena.wins as f64 + arena.draws as f64 * 0.5) / decisive.max(1) as f64;
        let promoted = candidate != baseline
            && arena.complete_pairs >= settings.pairs.div_ceil(2)
            && points >= 0.55
            && p <= 0.05
            && model::promote(&database, baseline, candidate)?;
        println!(
            "{}",
            json!({
                "round": round + 1, "training_games": settings.games, "finished_training_games": finished,
                "positions": samples.len(), "baseline": baseline, "candidate": candidate,
                "baseline_loss": loss(&samples, baseline, baseline), "candidate_loss": loss(&samples, baseline, candidate),
                "match": {"wins": arena.wins, "draws": arena.draws, "losses": arena.losses, "unfinished": arena.unfinished,
                          "score": points, "complete_pairs": arena.complete_pairs, "pairs_won": arena.pairs_won, "pairs_lost": arena.pairs_lost, "p_value": p},
                "promoted": promoted, "database": database,
            })
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openings_are_legal_and_gate_requires_decisive_pairs() {
        for opening in TRAINING_OPENINGS.iter().chain(MATCH_OPENINGS) {
            start(opening).unwrap();
        }
        let mut arena = Match::default();
        arena.add_pair(Some(1.0), Some(0.5));
        arena.add_pair(Some(0.0), None);
        assert_eq!(
            (arena.complete_pairs, arena.pairs_won, arena.unfinished),
            (1, 1, 1)
        );
        assert!((sign_test(1, 0) - 0.5).abs() < 1e-12);
        assert!(sign_test(6, 0) < 0.05);
        assert!(sign_test(0, 0) > 0.99);
    }
}
