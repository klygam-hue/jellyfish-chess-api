# SPDX-License-Identifier: GPL-3.0-or-later
from __future__ import annotations

import ctypes
import os
import random
import struct
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

import chess

from chess_engine.evaluation import evaluate
from chess_engine.native_search import NativeEngine, _library, create_engine, native_available
from chess_engine.search import Engine, MATE, SearchLimits


def perft(board, depth):
    if not depth:
        return 1
    result = 0
    for move in list(board.legal_moves):
        board.push(move)
        result += perft(board, depth-1)
        board.pop()
    return result


@unittest.skipUnless(native_available(), 'Optional C++ core is not built')
class NativeCoreTests(unittest.TestCase):
    @unittest.skipUnless(os.name == 'nt', 'Windows PE imports only')
    def test_windows_build_avoids_private_crt_dependency(self):
        binary = Path(_library()._name).read_bytes()
        pe = struct.unpack_from('<I', binary, 0x3c)[0]
        sections_count = struct.unpack_from('<H', binary, pe+6)[0]
        optional_size = struct.unpack_from('<H', binary, pe+20)[0]
        optional = pe+24
        directories = optional + (112 if struct.unpack_from('<H', binary, optional)[0] == 0x20b else 96)
        sections = [struct.unpack_from('<IIII', binary, optional+optional_size+i*40+8)
                    for i in range(sections_count)]

        def raw(rva):
            for virtual_size, virtual_address, raw_size, pointer in sections:
                if virtual_address <= rva < virtual_address+max(virtual_size, raw_size):
                    return pointer+rva-virtual_address
            return rva

        cursor = raw(struct.unpack_from('<I', binary, directories+8)[0])
        while any(binary[cursor:cursor+20]):
            name = raw(struct.unpack_from('<I', binary, cursor+12)[0])
            dependency = binary[name:binary.index(0, name)].decode('ascii').lower()
            self.assertNotIn('api-ms-win-crt-private', dependency)
            cursor += 20

    def test_standard_perft_counts(self):
        lib = _library()
        self.assertEqual(lib.sc_perft(chess.STARTING_FEN.encode(), 4), 197281)
        kiwi = b'r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1'
        self.assertEqual(lib.sc_perft(kiwi, 4), 4085603)

    def test_special_move_trees_match_python(self):
        for fen in [
            'k3r3/8/8/3pP3/8/8/8/4K3 w - d6 0 1',
            'r3k2r/8/8/8/2b5/8/8/R3K2R w KQkq - 0 1',
            '7k/P7/8/8/8/8/8/7K w - - 0 1',
            '4k3/8/8/8/8/8/4r3/4K3 w - - 0 1',
        ]:
            with self.subTest(fen=fen):
                b = chess.Board(fen)
                self.assertEqual(_library().sc_perft(fen.encode(), 3), perft(b, 3))

    def test_random_positions_have_identical_rules_and_static_evaluation(self):
        rng = random.Random(20261108)
        board = chess.Board()
        for index in range(2000):
            if board.is_game_over():
                board = chess.Board()
            fen = board.fen().encode()
            output = ctypes.create_string_buffer(8192)
            self.assertEqual(_library().sc_legal(fen, output, len(output)), 0)
            self.assertEqual(set(output.value.decode().split()), {m.uci() for m in board.legal_moves}, board.fen())
            self.assertEqual(_library().sc_evaluate(fen), evaluate(board), board.fen())
            board.push(rng.choice(list(board.legal_moves)))

    def test_pawn_cache_keeps_dynamic_blockers_and_king_safety(self):
        engine = NativeEngine(8, selective=False)
        positions = [
            "7k/8/4r3/4P3/8/8/8/K7 w - - 0 25",
            "7k/8/3r4/4P3/8/8/8/K7 w - - 0 25",
            "7k/8/8/4P3/3r4/8/6K1/8 w - - 0 25",
        ]
        for fen in positions + positions[::-1]:
            with self.subTest(fen=fen):
                board = chess.Board(fen)
                limits = SearchLimits(None, 3)
                expected = Engine(8, selective=False).search(board, limits)
                result = engine.search(board, limits)
                self.assertEqual(result.score, expected.score)
                self.assertIn(result.move, board.legal_moves)

    def test_native_search_finds_mate_and_free_queen(self):
        board = chess.Board('7k/5Q2/6K1/8/8/8/8/8 w - - 0 1')
        result = NativeEngine(1).search(board, SearchLimits(None, 3))
        board.push(result.move)
        self.assertTrue(board.is_checkmate())
        self.assertEqual(result.score, MATE-1)
        board = chess.Board('4k3/8/8/8/8/8/4q3/4R1K1 w - - 0 1')
        result = NativeEngine(1).search(board, SearchLimits(None, 4))
        self.assertEqual(result.move.uci(), 'e1e2')

    def test_full_width_search_scores_match_python(self):
        for fen in [chess.STARTING_FEN, '4k3/8/8/8/8/8/4q3/4R1K1 w - - 0 1',
                    '8/8/4k3/3p4/3P4/4K3/8/8 w - - 0 1',
                    '7k/P7/8/8/8/8/8/7K w - - 0 1']:
            with self.subTest(fen=fen):
                board = chess.Board(fen)
                native = NativeEngine(8, selective=False).search(board, SearchLimits(None, 4))
                python = Engine(8, selective=False).search(board, SearchLimits(None, 4))
                self.assertEqual(native.score, python.score)
                self.assertEqual(native.depth, python.depth)

    def test_lone_king_endgame_favors_the_edge_and_matches_python(self):
        for major in ('R', 'Q'):
            center = chess.Board(f'8/8/8/4k3/8/8/{major}3K3/8 w - - 0 1')
            edge = chess.Board(f'8/8/8/8/7k/5K2/{major}7/8 w - - 0 1')
            self.assertGreater(evaluate(edge), evaluate(center))
            for board in (center, edge, center.mirror(), edge.mirror()):
                self.assertEqual(_library().sc_evaluate(board.fen().encode()), evaluate(board))

    def test_restricted_search_does_not_poison_unrestricted_search(self):
        engine = NativeEngine(1)
        board = chess.Board('4k3/8/8/8/8/8/4q3/4R1K1 w - - 0 1')
        restricted = chess.Move.from_uci('g1h1')
        result = engine.search(board, SearchLimits(None, 3), root_moves=[restricted])
        self.assertEqual(result.move, restricted)
        result = engine.search(board, SearchLimits(None, 4))
        self.assertEqual(result.move.uci(), 'e1e2')
        with self.assertRaises(ValueError):
            engine.search(board, root_moves=[])

    def test_board_and_history_are_preserved_and_repetition_works(self):
        board = chess.Board()
        for uci in ('g1f3', 'g8f6', 'f3g1', 'f6g8') * 4:
            board.push_uci(uci)
        before = board.fen(), list(board.move_stack)
        engine = NativeEngine(1)
        result = engine.search(board, SearchLimits(None, 4))
        self.assertIsNone(result.move)
        self.assertEqual(result.score, 0)
        self.assertEqual(before, (board.fen(), board.move_stack))
        board.pop()
        result = engine.search(board, SearchLimits(None, 3))
        self.assertIn(result.move, board.legal_moves)

    def test_draw_and_mate_terminals(self):
        for fen in ['7k/5Q2/6K1/8/8/8/8/8 b - - 0 1',
                    '7k/6Q1/6K1/8/8/8/8/8 b - - 150 1',
                    '7k/8/8/8/8/8/8/K7 w - - 0 1',
                    '7k/8/8/6B1/8/4B3/8/K1B5 w - - 0 1',
                    chess.STARTING_BOARD_FEN + ' w KQkq - 150 76']:
            with self.subTest(fen=fen):
                board = chess.Board(fen)
                a = NativeEngine(1).search(board)
                b = Engine(1).search(board)
                self.assertEqual((a.move, a.score), (b.move, b.score))

    def test_stop_before_first_iteration_and_node_limit(self):
        stop = threading.Event(); stop.set()
        board = chess.Board(); engine = NativeEngine(1)
        result = engine.search(board, SearchLimits(None, None), stop_event=stop)
        self.assertTrue(result.stopped)
        self.assertEqual(result.depth, 0)
        self.assertIn(result.move, board.legal_moves)
        result = engine.search(board, SearchLimits(None, None, 200))
        self.assertEqual(result.nodes, 200)
        self.assertTrue(result.stopped)

    def test_running_search_can_stop_and_engine_can_be_reused(self):
        engine = NativeEngine(1); stop = threading.Event(); started = threading.Event(); results = []
        worker = threading.Thread(target=lambda: results.append(engine.search(
            chess.Board(), SearchLimits(None, None), stop_event=stop,
            on_iteration=lambda _: started.set())), daemon=True)
        worker.start()
        try:
            self.assertTrue(started.wait(2))
            stop.set(); worker.join(2)
            self.assertFalse(worker.is_alive())
            self.assertTrue(results[0].stopped)
            result = engine.search(chess.Board(), SearchLimits(None, 3))
            self.assertIn(result.move, chess.Board().legal_moves)
        finally:
            stop.set(); worker.join(2)

    def test_callback_exceptions_are_propagated(self):
        def failure(_):
            raise ValueError('Callback failed')
        engine = NativeEngine(1)
        with self.assertRaisesRegex(ValueError, 'Callback failed'):
            engine.search(chess.Board(), SearchLimits(1), on_iteration=failure)
        self.assertIn(engine.search(chess.Board(), SearchLimits(None, 2)).move, chess.Board().legal_moves)

    def test_cache_resize_and_clear(self):
        engine = NativeEngine(1)
        engine.search(chess.Board(), SearchLimits(None, 4))
        engine.set_hash_size(2); engine.clear()
        result = engine.search(chess.Board(), SearchLimits(None, 4))
        self.assertIn(result.move, chess.Board().legal_moves)
        for size in [0, 1025]:
            with self.assertRaises(ValueError):
                engine.set_hash_size(size)

    def test_time_limit_and_legal_variation(self):
        board = chess.Board()
        result = NativeEngine(1).search(board, SearchLimits(.04, None))
        self.assertLess(result.elapsed, .5)
        self.assertTrue(result.stopped)
        for move in result.pv:
            self.assertIn(move, board.legal_moves)
            board.push(move)

    def test_parallel_search_preserves_restrictions_and_exact_node_limit(self):
        library = _library()
        search = getattr(library, 'sc_search_parallel', None)
        if search is None:
            self.skipTest('Parallel search requires an updated library')
        search.argtypes = [*library.sc_search.argtypes[:-2], ctypes.c_int,
                           *library.sc_search.argtypes[-2:]]
        search.restype = ctypes.c_int
        board = chess.Board('4k3/8/8/8/8/8/4q3/4R1K1 w - - 0 1')
        engine = NativeEngine(8)
        output = ctypes.create_string_buffer(8192)
        stop, report = search.argtypes[9](), search.argtypes[10]()
        def run(nodes, roots):
            status = search(engine._handle, board.fen().encode(), b'', roots, b'',
                            0.6, 0, 6, nodes, stop, report, 1, 4, output, len(output))
            self.assertEqual(status, 0, output.value)
            score, depth, visited, elapsed, stopped, *line = output.value.decode().split()
            replay = board.copy()
            for move in line:
                replay.push(replay.parse_uci(move))
            return int(depth), int(visited), int(stopped), line
        self.assertEqual(run(0, b'e1e2 g1h1')[3][0], 'e1e2')
        depth, visited, stopped, line = run(200, b'')
        self.assertLessEqual(depth, 6)
        self.assertEqual((visited, stopped), (200, 1))
        self.assertTrue(line)

    def test_invalid_positions_rejected_at_python_boundary(self):
        with self.assertRaises(ValueError):
            NativeEngine(1).search(chess.Board(None))


class BackendSelectionTests(unittest.TestCase):
    def test_broken_optional_build_does_not_break_auto_mode(self):
        _library.cache_clear()
        try:
            with patch('chess_engine.native_search._load_library', side_effect=OSError('Bad build')), patch.dict(
                    os.environ, {'JELLYFISH_BACKEND': 'auto'}), self.assertLogs('chess_engine.native_search', level='WARNING'):
                self.assertIsInstance(create_engine(1), Engine)
        finally:
            _library.cache_clear()

    def test_python_backend_can_be_explicitly_selected(self):
        with patch.dict(os.environ, {'JELLYFISH_BACKEND': 'python'}):
            self.assertIsInstance(create_engine(1), Engine)

    def test_missing_optional_build_uses_python(self):
        with patch('chess_engine.native_search._library', return_value=None), patch.dict(
                os.environ, {'JELLYFISH_BACKEND': 'auto'}):
            self.assertIsInstance(create_engine(1), Engine)
        with patch('chess_engine.native_search._library', return_value=None), patch.dict(
                os.environ, {'JELLYFISH_BACKEND': 'cpp'}):
            with self.assertRaises(RuntimeError):
                create_engine(1)


if __name__ == '__main__':
    unittest.main()
