use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use shakmaty::Position;

use crate::{
    engine::{Control, Engine, Limits, MAX_DEPTH, Search},
    position::{Game, legal_uci, plan, uci},
};

pub const REVIEW_DEPTH: i32 = 24;
const LINE_COUNT: usize = 5;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Review {
    pub best: Search,
    pub candidates: Vec<Search>,
    pub replies: Vec<Search>,
    pub target_depth: i32,
}

fn alternatives(game: &Game, roots: &str) -> Vec<String> {
    game.board
        .legal_moves()
        .iter()
        .map(|&mv| uci(mv))
        .filter(|mv| roots.is_empty() || roots.split_whitespace().any(|root| root == mv))
        .collect()
}

struct Budget {
    started: Instant,
    limits: Limits<'static>,
    stop: Option<Arc<AtomicBool>>,
    nodes: u64,
    stopped: bool,
}

impl Budget {
    fn remaining(&self) -> f64 {
        (self.limits.cap - self.started.elapsed().as_secs_f64()).max(0.0)
    }

    fn collect(
        &mut self,
        engine: &Engine,
        game: &Game,
        hints: &str,
        mut roots: Vec<String>,
        lines: &mut Vec<Search>,
        reserved: usize,
        depth: i32,
    ) {
        while lines.len() < LINE_COUNT && !roots.is_empty() {
            if self
                .stop
                .as_ref()
                .is_some_and(|stop| stop.load(Ordering::Relaxed))
            {
                self.stopped = true;
                break;
            }
            let cap = if self.limits.cap > 0.0 {
                let remaining = self.remaining();
                if remaining < 0.001 {
                    self.stopped = true;
                    break;
                }
                remaining / (reserved + roots.len().min(LINE_COUNT - lines.len())) as f64
            } else {
                0.0
            };
            let root_moves = if roots.len() == game.board.legal_moves().len() {
                String::new()
            } else {
                roots.join(" ")
            };
            let Some(result) = engine.run_cached(
                game,
                hints,
                Limits {
                    cap,
                    soft: 0.0,
                    depth,
                    roots: &root_moves,
                    threads: engine.workers(depth, cap, 0).min(self.limits.threads),
                    ..self.limits
                },
                self.stop.as_ref().map(|stop| Control {
                    stop: stop.clone(),
                    progress: None,
                }),
            ) else {
                break;
            };
            self.nodes += result.nodes;
            self.stopped |= result.stopped;
            let Some(first) = result.variation.first() else {
                break;
            };
            if !roots.contains(first) {
                break;
            }
            roots.retain(|mv| mv != first);
            lines.push(result);
        }
    }
}

impl Review {
    fn valid(&self, game: &Game, limits: Limits<'_>) -> bool {
        let expected = REVIEW_DEPTH.min(if limits.depth == 0 {
            MAX_DEPTH
        } else {
            limits.depth
        });
        if self.target_depth != expected || !self.best.valid(game, limits) {
            return false;
        }
        let candidates = alternatives(game, limits.roots);
        if self.candidates.len() != candidates.len().min(LINE_COUNT)
            || self
                .candidates
                .first()
                .and_then(|line| line.variation.first())
                != self.best.variation.first()
        {
            return false;
        }
        let mut opponent = game.clone();
        let Some(mv) = self
            .best
            .variation
            .first()
            .and_then(|text| legal_uci(&opponent.board, text))
        else {
            return false;
        };
        opponent.push(mv);
        let expected_replies = if opponent.outcome(true).is_some() {
            0
        } else {
            opponent.board.legal_moves().len().min(LINE_COUNT)
        };
        if self.replies.len() != expected_replies {
            return false;
        }
        for (game, lines, limits) in [
            (game, &self.candidates, limits),
            (
                &opponent,
                &self.replies,
                Limits {
                    depth: expected,
                    roots: "",
                    ..limits
                },
            ),
        ] {
            let mut first_moves = std::collections::HashSet::new();
            for line in lines {
                if !line.valid(game, limits) || !first_moves.insert(&line.variation[0]) {
                    return false;
                }
            }
        }
        true
    }

    fn complete(&self, depth: i32) -> bool {
        self.best.complete(depth)
            && self
                .candidates
                .iter()
                .chain(&self.replies)
                .all(|line| line.complete(self.target_depth))
    }

    fn mark_cached(&mut self) {
        self.best.mark_cached();
        for line in self.candidates.iter_mut().chain(&mut self.replies) {
            line.mark_cached();
        }
    }
}

pub fn review(
    engine: &Engine,
    game: &Game,
    hints: &str,
    limits: Limits<'_>,
    control: Option<Control>,
) -> Option<Review> {
    let started = Instant::now();
    let cancel = control.as_ref().map(|control| control.stop.clone());
    let stopped = || {
        cancel
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::Relaxed))
    };
    let key = engine
        .memory
        .as_ref()
        .filter(|_| limits.nodes == 0 && !stopped())
        .map(|memory| memory.search_key("review", game, hints, limits));
    if let (Some(memory), Some(key)) = (&engine.memory, &key)
        && let Some(mut review) = memory.recall::<Review>(key, limits.cap, limits.soft)
        && review.valid(game, limits)
        && !stopped()
    {
        review.mark_cached();
        review.best.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        if let Some(callback) = control
            .as_ref()
            .and_then(|control| control.progress.as_ref())
        {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                callback(review.best.clone())
            }));
        }
        return Some(review);
    }
    let result = calculate(engine, game, hints, limits, control)?;
    if let (Some(memory), Some(key)) = (&engine.memory, &key)
        && result.valid(game, limits)
        && !stopped()
    {
        let quality = result
            .candidates
            .iter()
            .chain(&result.replies)
            .map(|line| line.depth)
            .min()
            .unwrap_or(result.best.depth);
        memory.remember(
            key,
            &result,
            result.complete(limits.depth),
            limits.cap,
            limits.soft,
            quality,
        );
    }
    Some(result)
}

fn calculate(
    engine: &Engine,
    game: &Game,
    hints: &str,
    limits: Limits<'_>,
    control: Option<Control>,
) -> Option<Review> {
    let target_depth = REVIEW_DEPTH.min(if limits.depth == 0 {
        MAX_DEPTH
    } else {
        limits.depth
    });
    let mut budget = Budget {
        started: Instant::now(),
        limits: Limits {
            roots: "",
            ..limits
        },
        stop: control.as_ref().map(|control| control.stop.clone()),
        nodes: 0,
        stopped: false,
    };
    let roots = alternatives(game, limits.roots);
    let primary_cap = if limits.cap > 0.0 && !roots.is_empty() && limits.nodes == 0 {
        limits.cap * if limits.cap < 1.0 { 0.80 } else { 0.70 }
    } else {
        limits.cap
    };
    let first = engine.run_cached(
        game,
        hints,
        Limits {
            cap: primary_cap,
            soft: limits.soft.min(primary_cap),
            ..limits
        },
        control,
    )?;
    if first.variation.is_empty() || limits.nodes != 0 {
        return Some(Review {
            best: first,
            candidates: Vec::new(),
            replies: Vec::new(),
            target_depth,
        });
    }
    budget.nodes = first.nodes;
    budget.stopped = first.stopped;
    let mut candidates = vec![first.clone()];
    let mut best = first;
    let remaining = roots
        .into_iter()
        .filter(|mv| Some(mv) != best.variation.first())
        .collect();
    budget.collect(
        engine,
        game,
        hints,
        remaining,
        &mut candidates,
        LINE_COUNT,
        target_depth,
    );
    for result in &candidates[1..] {
        if result.depth >= best.depth && result.score > best.score {
            best = result.clone();
        }
    }
    if let Some(index) = candidates
        .iter()
        .position(|result| result.variation.first() == best.variation.first())
    {
        candidates.swap(0, index);
    }
    let mut opponent = game.clone();
    opponent.push(legal_uci(&opponent.board, best.variation.first()?)?);
    let mut replies = Vec::new();
    if opponent.outcome(true).is_none() {
        budget.collect(
            engine,
            &opponent,
            &plan(&opponent.board).hints(),
            alternatives(&opponent, ""),
            &mut replies,
            0,
            target_depth,
        );
    }
    if let Some(reply) = replies
        .first()
        .filter(|reply| reply.depth > 0 && reply.depth + 1 >= best.depth)
    {
        let score = -reply.score;
        best.score = if score.abs() >= 29_000 {
            score - score.signum()
        } else {
            score
        };
        best.variation.truncate(1);
        best.variation.extend(reply.variation.iter().cloned());
        best.variation.truncate(if limits.depth == 0 {
            MAX_DEPTH
        } else {
            limits.depth
        } as usize);
    }
    for line in candidates.iter_mut().chain(replies.iter_mut()) {
        line.variation.truncate(target_depth as usize);
    }
    best.cached = candidates.iter().chain(&replies).all(|line| line.cached);
    best.nodes = budget.nodes;
    best.elapsed_ms = budget.started.elapsed().as_secs_f64() * 1000.0;
    best.stopped = budget.stopped;
    Some(Review {
        best,
        candidates,
        replies,
        target_depth,
    })
}
