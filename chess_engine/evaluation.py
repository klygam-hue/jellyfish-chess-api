"""A tapered, deterministic evaluation. Scores are in centipawns."""

import chess

MG_VALUE = (0, 100, 325, 340, 500, 975, 0)
EG_VALUE = (0, 120, 305, 325, 525, 950, 0)
PHASE = (0, 0, 1, 1, 2, 4, 0)


def _piece_square(piece: int, square: int) -> tuple[int, int]:
    file = chess.square_file(square)
    rank = chess.square_rank(square)
    center = 7 - (abs(2 * file - 7) + abs(2 * rank - 7)) / 2
    if piece == chess.PAWN:
        return int(rank * 7 + center * 5), int(rank * 12 + center * 3)
    if piece == chess.KNIGHT:
        return int(center * 14 - (12 if rank == 0 else 0)), int(center * 10)
    if piece == chess.BISHOP:
        return int(center * 7 + rank * 2), int(center * 7)
    if piece == chess.ROOK:
        return (20 if rank == 6 else 0) + int(center * 2), int(center * 4)
    if piece == chess.QUEEN:
        return int(center * 3 - rank * 2), int(center * 6)
    shelter = 28 if rank == 0 and file in (1, 2, 6) else 0
    return shelter - int(center * 10 + rank * 8), int(center * 14)


MG_TABLE = tuple(tuple(_piece_square(p, sq)[0] for sq in chess.SQUARES) for p in range(7))
EG_TABLE = tuple(tuple(_piece_square(p, sq)[1] for sq in chess.SQUARES) for p in range(7))
FILE_MASKS = tuple(chess.BB_FILES[file] for file in range(8))
PASSED_MASKS = {
    color: tuple(
        sum(
            chess.BB_SQUARES[other]
            for other in chess.SQUARES
            if abs(chess.square_file(other) - chess.square_file(sq)) <= 1
            and ((other // 8 > sq // 8) if color else (other // 8 < sq // 8))
        )
        for sq in chess.SQUARES
    ) for color in chess.COLORS
}


def knight_outpost(square: chess.Square, color: chess.Color, pawns: int, enemy_pawns: int) -> bool:
    rank = (square if color else square ^ 56) // 8
    return (3 <= rank <= 5 and bool(pawns & chess.BB_PAWN_ATTACKS[not color][square])
            and not enemy_pawns & PASSED_MASKS[color][square] & ~FILE_MASKS[square % 8])


def evaluate(board: chess.Board) -> int:
    """Return a score from the side-to-move perspective; caller handles terminals."""
    mg = 0
    eg = 0
    phase = 0
    for color in chess.COLORS:
        sign = 1 if color == chess.WHITE else -1
        own = board.occupied_co[color]
        pawns = board.pawns & own
        enemy_pawns = board.pawns & board.occupied_co[not color]
        cmg = 0
        ceg = 0
        for piece in chess.PIECE_TYPES:
            pieces = board.pieces_mask(piece, color)
            count = pieces.bit_count()
            phase += PHASE[piece] * count
            cmg += MG_VALUE[piece] * count
            ceg += EG_VALUE[piece] * count
            if piece == chess.BISHOP and count >= 2:
                cmg += 30
                ceg += 45
            for square in chess.scan_forward(pieces):
                relative = square if color == chess.WHITE else chess.square_mirror(square)
                cmg += MG_TABLE[piece][relative]
                ceg += EG_TABLE[piece][relative]
                if piece in (chess.KNIGHT, chess.BISHOP, chess.ROOK, chess.QUEEN):
                    mobility = (board.attacks_mask(square) & ~own).bit_count()
                    cmg += mobility * (4 if piece in (chess.KNIGHT, chess.BISHOP) else 2)
                    ceg += mobility * 3
                if piece == chess.KNIGHT and knight_outpost(square, color, pawns, enemy_pawns):
                    cmg += 22
                    ceg += 10
                if piece == chess.ROOK:
                    file_mask = FILE_MASKS[square % 8]
                    if not pawns & file_mask:
                        cmg += 12 if enemy_pawns & file_mask else 25
                        ceg += 10
                if piece == chess.PAWN:
                    file = square % 8
                    adjacent = (FILE_MASKS[file - 1] if file else 0) | (FILE_MASKS[file + 1] if file < 7 else 0)
                    if not pawns & adjacent:
                        cmg -= 14
                        ceg -= 12
                    if not enemy_pawns & PASSED_MASKS[color][square]:
                        rank = relative // 8
                        cmg += rank * rank * 2
                        ceg += rank * rank * 5
                        if pawns & chess.BB_PAWN_ATTACKS[not color][square]:
                            cmg += rank * 3
                            ceg += rank * 6
                        if rank < 7 and board.occupied_co[not color] & chess.BB_SQUARES[square + (8 if color else -8)]:
                            ceg -= rank * 4
        for file_mask in FILE_MASKS:
            doubled = max(0, (pawns & file_mask).bit_count() - 1)
            cmg -= doubled * 14
            ceg -= doubled * 20
        king = board.king(color)
        if king is not None:
            forward_rank = king // 8 + (1 if color else -1)
            if 0 <= forward_rank < 8:
                for file in range(max(0, king % 8 - 1), min(8, king % 8 + 2)):
                    if pawns & chess.BB_SQUARES[chess.square(file, forward_rank)]:
                        cmg += 12
            ring = chess.BB_KING_ATTACKS[king]
            danger = sum(board.is_attacked_by(not color, sq) for sq in chess.scan_forward(ring))
            cmg -= danger * 9
        mg += sign * cmg
        eg += sign * ceg
    phase = min(24, phase)
    score = (mg * phase + eg * (24 - phase)) // 24
    major = board.rooks | board.queens
    if major and board.occupied.bit_count() == 3:
        attacker = bool(major & board.occupied_co[chess.WHITE])
        friendly, enemy = board.king(attacker), board.king(not attacker)
        if friendly is not None and enemy is not None:
            file, rank = chess.square_file(enemy), chess.square_rank(enemy)
            edge = min(file, 7 - file, rank, 7 - rank)
            bonus = 40 * (3 - edge) + 16 * (7 - chess.square_distance(friendly, enemy))
            score += bonus if attacker else -bonus
    return (score if board.turn == chess.WHITE else -score) + 10
