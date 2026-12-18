"""Interruptible iterative-deepening PVS/alpha-beta search over legal moves only."""

from __future__ import annotations

from collections import Counter
from dataclasses import dataclass
import math
import threading
import time
from typing import Callable, Mapping

import chess

from .evaluation import MG_VALUE, evaluate
from .position import position_key

MATE = 30_000
MATE_THRESHOLD = 29_000
INF = 32_000
MAX_PLY = 191
EXACT, LOWER, UPPER = 0, 1, 2


@dataclass(frozen=True)
class SearchLimits:
    time_limit: float | None = 5.0
    max_depth: int | None = 64
    node_limit: int | None = None
    soft_time_limit: float | None = None

    def __post_init__(self) -> None:
        if self.time_limit is not None and (not math.isfinite(self.time_limit) or self.time_limit <= 0):
            raise ValueError("Время на ход должно быть положительным конечным числом.")
        if self.max_depth is not None and not 1 <= self.max_depth < MAX_PLY:
            raise ValueError(f"Глубина должна быть от 1 до {MAX_PLY - 1}.")
        if self.node_limit is not None and self.node_limit < 1:
            raise ValueError("Лимит узлов должен быть положительным.")
        if self.soft_time_limit is not None and (
                not math.isfinite(self.soft_time_limit) or self.soft_time_limit <= 0
                or self.time_limit is None or self.soft_time_limit > self.time_limit):
            raise ValueError("Мягкий бюджет должен быть положительным и не превышать общий бюджет.")


@dataclass(frozen=True)
class SearchResult:
    move: chess.Move | None
    score: int
    depth: int
    nodes: int
    elapsed: float
    pv: tuple[chess.Move, ...] = ()
    stopped: bool = False

    @property
    def nps(self) -> int:
        return int(self.nodes / max(self.elapsed, 0.001))


@dataclass(slots=True)
class TTEntry:
    depth: int
    score: int
    bound: int
    move: chess.Move | None


class SearchStopped(Exception):
    pass


class Repetitions:
    """Incremental repetition counts, restored on every unmake.

    The context signature is part of the TT key, so an evaluation from a
    different repetition history is not reused as though histories were equal.
    Like ordinary Zobrist hashing, the signature has a theoretical collision risk.
    """

    def __init__(self, board: chess.Board):
        previous = board.copy(stack=True)
        self.counts: Counter = Counter()
        while True:
            self.counts[position_key(previous)] += 1
            if not previous.move_stack or previous.halfmove_clock == 0:
                break
            rights = previous.castling_rights
            previous.pop()
            if previous.castling_rights != rights:
                break
        self.signature = 0
        for key, count in self.counts.items():
            self.signature ^= hash((key, count))
        self.undo: list[tuple[tuple, Counter | None, int]] = []

    def push(self, board: chess.Board, old_rights: int) -> None:
        key = position_key(board)
        signature = self.signature
        old_counts = None
        if board.halfmove_clock == 0 or board.castling_rights != old_rights:
            old_counts = self.counts
            self.counts = Counter({key: 1})
            self.signature = hash((key, 1))
        else:
            old = self.counts[key]
            if old:
                self.signature ^= hash((key, old))
            self.counts[key] = old + 1
            self.signature ^= hash((key, old + 1))
        self.undo.append((key, old_counts, signature))

    def pop(self) -> None:
        key, old_counts, self.signature = self.undo.pop()
        if old_counts is not None:
            self.counts = old_counts
        else:
            self.counts[key] -= 1
            if self.counts[key] == 0:
                del self.counts[key]


class Engine:
    """One search at a time per Engine instance; stop via a threading.Event."""

    def __init__(self, hash_mb: int = 32, *, selective: bool = True):
        self.tt: dict[tuple, TTEntry] = {}
        self.selective = selective
        self.set_hash_size(hash_mb)

    def set_hash_size(self, hash_mb: int) -> None:
        if not 1 <= hash_mb <= 1024:
            raise ValueError("Hash должен быть от 1 до 1024 МБ.")
        self.tt_capacity = max(1000, hash_mb * 1024 * 1024 // 600)
        self.tt.clear()

    def clear(self) -> None:
        self.tt.clear()

    def search(
        self,
        position: chess.Board,
        limits: SearchLimits | None = None,
        *,
        stop_event: threading.Event | None = None,
        on_iteration: Callable[[SearchResult], None] | None = None,
        book_hints: Mapping[chess.Move, float] | None = None,
        root_moves: list[chess.Move] | None = None,
    ) -> SearchResult:
        if type(position) is not chess.Board or position.chess960 or not position.is_valid():
            raise ValueError("Движок принимает только корректные позиции обычных шахмат.")
        self.board = position.copy(stack=True)
        self.limits = limits or SearchLimits()
        self.stop_event = stop_event if stop_event is not None else threading.Event()
        self.started = time.perf_counter()
        self.deadline = self.started + self.limits.time_limit if self.limits.time_limit is not None else math.inf
        self.nodes = 0
        self.repetitions = Repetitions(self.board)
        self.killers: list[list[chess.Move]] = [[] for _ in range(MAX_PLY + 1)]
        self.history: dict[tuple, int] = {}
        self.pv: list[list[chess.Move]] = [[] for _ in range(MAX_PLY + 2)]
        self.book_hints = book_hints or {}
        legal = list(self.board.legal_moves)
        if root_moves is not None:
            requested = set(root_moves)
            if not requested or not requested.issubset(set(legal)):
                raise ValueError("searchmoves должен содержать только легальные ходы.")
            legal = [move for move in legal if move in requested]
        self.root_moves = set(legal)
        outcome = self.board.outcome(claim_draw=False)
        if outcome is not None:
            score = -MATE if self.board.is_checkmate() else 0
            return SearchResult(None, score, 0, 0, time.perf_counter() - self.started)
        fallback = self._ordered(legal, None, 0)[0]
        best = SearchResult(fallback, evaluate(self.board), 0, 0, 0.0, (fallback,))
        stopped = False
        stable = 0
        for depth in range(1, (self.limits.max_depth or MAX_PLY - 1) + 1):
            try:
                self._check_stop()
                alpha, beta = -INF, INF
                if depth >= 4:
                    alpha, beta = max(-INF, best.score - 40), min(INF, best.score + 40)
                score = self._negamax(depth, alpha, beta, 0)
                if score <= alpha or score >= beta:
                    score = self._negamax(depth, -INF, INF, 0)
                pv = tuple(self.pv[0])
                if not pv or pv[0] not in self.root_moves:
                    raise RuntimeError("Поиск не вернул допустимый главный вариант.")
                stable = stable + 1 if pv[0] == best.move and abs(score - best.score) <= 20 else 0
                best = SearchResult(pv[0], score, depth, self.nodes, time.perf_counter() - self.started, pv)
                if on_iteration is not None:
                    on_iteration(best)
                if abs(score) >= MATE_THRESHOLD and MATE - abs(score) <= depth:
                    break
                if (self.limits.soft_time_limit is not None
                        and best.elapsed >= self.limits.soft_time_limit
                        and stable >= 3 and depth >= 4):
                    break
            except SearchStopped:
                stopped = True
                break
        if best.move not in position.legal_moves:
            raise RuntimeError("Внутренняя ошибка: найден нелегальный ход.")
        return SearchResult(best.move, best.score, best.depth, self.nodes,
                            time.perf_counter() - self.started, best.pv, stopped)

    def _check_stop(self) -> None:
        if self.stop_event.is_set() or time.perf_counter() >= self.deadline:
            raise SearchStopped
        if self.limits.node_limit is not None and self.nodes >= self.limits.node_limit:
            raise SearchStopped

    def _visit(self) -> None:
        self._check_stop()
        self.nodes += 1

    def _push(self, move: chess.Move) -> None:
        rights = self.board.castling_rights
        self.board.push(move)
        self.repetitions.push(self.board, rights)

    def _pop(self) -> None:
        self.repetitions.pop()
        self.board.pop()

    def _draw(self) -> bool:
        return (self.board.halfmove_clock >= 100 or self.board.is_insufficient_material()
                or self.repetitions.counts[position_key(self.board)] >= 3)

    def _tt_key(self) -> tuple:
        return position_key(self.board), self.board.halfmove_clock, self.repetitions.signature

    @staticmethod
    def _pack_score(score: int, ply: int) -> int:
        return score + ply if score >= MATE_THRESHOLD else score - ply if score <= -MATE_THRESHOLD else score

    @staticmethod
    def _unpack_score(score: int, ply: int) -> int:
        return score - ply if score >= MATE_THRESHOLD else score + ply if score <= -MATE_THRESHOLD else score

    def _ordered(self, moves: list[chess.Move], tt_move: chess.Move | None, ply: int) -> list[chess.Move]:
        def priority(move: chess.Move) -> float:
            if move == tt_move:
                return 10_000_000
            promotion = MG_VALUE[move.promotion] if move.promotion else 0
            if self.board.is_capture(move):
                victim = self.board.piece_type_at(move.to_square) or chess.PAWN
                attacker = self.board.piece_type_at(move.from_square) or chess.PAWN
                return 1_000_000 + MG_VALUE[victim] * 16 - MG_VALUE[attacker] + promotion
            if promotion:
                return 900_000 + promotion
            if move in self.killers[ply]:
                return 800_000 - self.killers[ply].index(move)
            value = self.history.get((self.board.turn, move.from_square, move.to_square), 0)
            if ply == 0:
                value += min(100_000, self.book_hints.get(move, 0) * 1000)
            return value
        return sorted(moves, key=priority, reverse=True)

    def _negamax(self, depth: int, alpha: int, beta: int, ply: int) -> int:
        self._visit()
        self.pv[ply] = []
        legal = list(self.board.legal_moves)
        in_check = self.board.is_check()
        if not legal:
            return -MATE + ply if in_check else 0
        if ply > 0 and self._draw():
            return 0
        if ply >= MAX_PLY - 1:
            return evaluate(self.board)
        if depth <= 0:
            return self._quiescence(alpha, beta, ply, 0, legal)
        if ply == 0:
            legal = [move for move in legal if move in self.root_moves]
        original_alpha = alpha
        key = self._tt_key()
        entry = self.tt.get(key)
        tt_move = entry.move if entry and entry.move in legal else None
        if ply > 0 and entry is not None and entry.depth >= depth:
            score = self._unpack_score(entry.score, ply)
            if entry.bound == EXACT or (entry.bound == LOWER and score >= beta) or (entry.bound == UPPER and score <= alpha):
                self.pv[ply] = [tt_move] if tt_move is not None else []
                return score
        best_score = -INF
        best_move = None
        for index, move in enumerate(self._ordered(legal, tt_move, ply)):
            quiet = not self.board.is_capture(move) and not move.promotion
            self._push(move)
            try:
                if index == 0:
                    score = -self._negamax(depth - 1, -beta, -alpha, ply + 1)
                else:
                    reduction = int(self.selective and depth >= 3 and index >= 4
                                    and quiet and not in_check and not self.board.is_check()
                                    and beta - alpha == 1 and move not in self.killers[ply])
                    score = -self._negamax(depth - 1 - reduction, -alpha - 1, -alpha, ply + 1)
                    if reduction and score > alpha:
                        score = -self._negamax(depth - 1, -alpha - 1, -alpha, ply + 1)
                    if alpha < score < beta:
                        score = -self._negamax(depth - 1, -beta, -alpha, ply + 1)
            finally:
                self._pop()
            if score > best_score:
                best_score, best_move = score, move
            if score > alpha:
                alpha = score
                self.pv[ply] = [move, *self.pv[ply + 1]]
            if alpha >= beta:
                if quiet:
                    self.killers[ply] = [move, *[m for m in self.killers[ply] if m != move]][:2]
                    hkey = (self.board.turn, move.from_square, move.to_square)
                    self.history[hkey] = min(200_000, self.history.get(hkey, 0) + depth * depth)
                break
        bound = UPPER if best_score <= original_alpha else LOWER if best_score >= beta else EXACT
        if len(self.tt) >= self.tt_capacity:
            for old in list(self.tt)[:max(1, self.tt_capacity // 4)]:
                del self.tt[old]
        if ply > 0 or len(self.root_moves) == len(list(self.board.legal_moves)):
            self.tt[key] = TTEntry(depth, self._pack_score(best_score, ply), bound, best_move)
        return best_score

    def _quiescence(self, alpha: int, beta: int, ply: int, qdepth: int,
                    legal: list[chess.Move] | None = None) -> int:
        self._visit()
        self.pv[ply] = []
        if legal is None:
            legal = list(self.board.legal_moves)
        in_check = self.board.is_check()
        if not legal:
            return -MATE + ply if in_check else 0
        if self._draw():
            return 0
        if ply >= MAX_PLY - 1:
            return evaluate(self.board)
        if not in_check:
            stand_pat = evaluate(self.board)
            if stand_pat >= beta:
                return stand_pat
            alpha = max(alpha, stand_pat)
            if qdepth >= 16:
                return alpha
            legal = [move for move in legal if self.board.is_capture(move) or move.promotion]
        for move in self._ordered(legal, None, ply):
            self._push(move)
            try:
                score = -self._quiescence(-beta, -alpha, ply + 1, qdepth + 1)
            finally:
                self._pop()
            if score >= beta:
                return score
            if score > alpha:
                alpha = score
                self.pv[ply] = [move, *self.pv[ply + 1]]
        return alpha


def score_text(score: int) -> str:
    if abs(score) >= MATE_THRESHOLD:
        distance = (MATE - abs(score) + 1) // 2
        return f"мат {'+' if score > 0 else '-'}{distance}"
    return f"{score / 100:+.2f}"


def pv_san(board: chess.Board, moves: tuple[chess.Move, ...]) -> str:
    replay = board.copy(stack=False)
    text = []
    for move in moves:
        if move not in replay.legal_moves:
            break
        text.append(replay.san(move))
        replay.push(move)
    return " ".join(text)
