"""Public python-chess APIs for position identity and validated input."""

import chess


def position_key(board: chess.Board) -> tuple:
    """FIDE repetition identity; a non-capturable en passant square is irrelevant."""
    return (
        board.pawns, board.knights, board.bishops, board.rooks,
        board.queens, board.kings, board.occupied_co[chess.WHITE],
        board.occupied_co[chess.BLACK], board.turn, board.castling_rights,
        board.ep_square if board.ep_square is not None and board.has_legal_en_passant() else None,
    )


def validated_board(fen: str = chess.STARTING_FEN) -> chess.Board:
    board = chess.Board(fen)
    if not board.is_valid():
        raise ValueError(f"Некорректная шахматная позиция (status={board.status()}).")
    return board


def parse_move(board: chess.Board, text: str) -> chess.Move:
    """Accept SAN or UCI, but never a null move or an illegal move."""
    for parse in (board.parse_uci, board.parse_san):
        try:
            move = parse(text.strip())
            if move and move in board.legal_moves:
                return move
        except ValueError:
            pass
    raise ValueError("Нелегальный или непонятный ход. Примеры: e2e4, Nf3, O-O, e7e8q.")
