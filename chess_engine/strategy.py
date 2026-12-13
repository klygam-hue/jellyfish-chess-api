"""Private positional objectives for ordering the bot's candidate moves."""

from dataclasses import dataclass

import chess

from .evaluation import EG_TABLE, FILE_MASKS, MG_TABLE, PASSED_MASKS, knight_outpost


@dataclass(frozen=True, slots=True)
class PositionPlan:
    goal: str
    priorities: dict[chess.Move, int]


def plan_position(board: chess.Board) -> PositionPlan:
    """Find an objective with a legal first step. Search still decides the move."""
    moves = list(board.legal_moves)
    if board.is_check() or any(move.promotion for move in moves):
        return PositionPlan("tactics", {})

    color = board.turn
    mirror = 0 if color else 56
    enemy_mirror = mirror ^ 56
    step = 8 if color else -8
    pawns = board.pieces_mask(chess.PAWN, color)
    enemy_pawns = board.pieces_mask(chess.PAWN, not color)
    endgame = board.occupied.bit_count() <= 12
    table = EG_TABLE if endgame else MG_TABLE
    home_rank = chess.BB_RANK_1 if color else chess.BB_RANK_8
    undeveloped = (board.knights | board.bishops) & board.occupied_co[color] & home_rank
    opening = board.fullmove_number <= 12 and undeveloped.bit_count() >= 2

    blockades = {
        square - step: 250 + 30 * ((square ^ enemy_mirror) // 8)
        for square in chess.scan_forward(enemy_pawns)
        if (square ^ enemy_mirror) // 8 >= 5 and not pawns & PASSED_MASKS[not color][square]
    }
    passers = {
        square for square in chess.scan_forward(pawns)
        if endgame and (square ^ mirror) // 8 >= 3 and not enemy_pawns & PASSED_MASKS[color][square]
    }

    candidates: dict[str, dict[chess.Move, int]] = {
        goal: {} for goal in ("block_passed_pawn", "advance_passed_pawn", "develop", "knight_outpost",
                              "open_file", "improve_activity")
    }
    for move in moves:
        if board.is_capture(move):
            continue
        source, target = move.from_square, move.to_square
        piece = board.piece_type_at(source)
        destination = target ^ mirror
        gain = table[piece][destination] - table[piece][source ^ mirror]
        if gain > 0:
            candidates["improve_activity"][move] = gain
        if target in blockades:
            candidates["block_passed_pawn"][move] = blockades[target]
        if source in passers:
            candidates["advance_passed_pawn"][move] = 220 + 25 * (destination // 8)
        if opening:
            if board.is_castling(move):
                candidates["develop"][move] = 300
            elif (chess.BB_SQUARES[source] & undeveloped
                  or (piece == chess.PAWN and chess.BB_SQUARES[target] & chess.BB_CENTER)):
                candidates["develop"][move] = 160 + max(0, gain)
        if piece == chess.KNIGHT and knight_outpost(target, color, pawns, enemy_pawns):
            candidates["knight_outpost"][move] = 200 + max(0, gain)
        if piece == chess.ROOK and chess.square_file(source) != chess.square_file(target):
            file_mask = FILE_MASKS[target % 8]
            if not pawns & file_mask:
                candidates["open_file"][move] = 120 if enemy_pawns & file_mask else 185

    return next((PositionPlan(goal, hints) for goal, hints in candidates.items() if hints),
                PositionPlan("none", {}))
