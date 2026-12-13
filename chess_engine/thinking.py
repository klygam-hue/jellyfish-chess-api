"""Position-dependent time allocation within the caller's search budget."""

from dataclasses import dataclass
import math

import chess


@dataclass(frozen=True)
class ThinkingPlan:
    cap: float
    target: float
    reason: str
    legal_count: int


def plan_thinking(board: chess.Board, cap: float) -> ThinkingPlan:
    if not math.isfinite(cap) or cap <= 0:
        raise ValueError("Positive finite time limit required")
    moves = list(board.legal_moves)
    if len(moves) <= 1:
        return ThinkingPlan(cap, min(cap, .01), "forced", len(moves))
    captures = [move for move in moves if board.is_capture(move)]
    if board.is_check():
        reason, factor = "check", .98
    elif any(move.promotion for move in moves):
        reason, factor = "promotion", .95
    elif len(captures) >= 3 or _exposed_major_piece(board):
        reason, factor = "tactical", .92
    elif board.occupied.bit_count() <= 10:
        reason, factor = "endgame", .72
    elif board.fullmove_number <= 8 and not captures:
        reason, factor = "opening", .30
    else:
        reason, factor = "balanced", .55
    return ThinkingPlan(cap, min(cap, max(.001, cap * factor)), reason, len(moves))


def _exposed_major_piece(board: chess.Board) -> bool:
    for piece in (chess.ROOK, chess.QUEEN):
        for square in board.pieces(piece, board.turn):
            if board.is_attacked_by(not board.turn, square) and not board.is_attacked_by(board.turn, square):
                return True
    return False
