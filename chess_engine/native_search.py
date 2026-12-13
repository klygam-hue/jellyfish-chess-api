"""Optional C++ core with the same public search interface as the Python core."""
from __future__ import annotations

import ctypes
from functools import lru_cache
import hashlib
import json
import logging
import math
import os
from pathlib import Path
import threading
import weakref

import chess

from .search import Engine as PythonEngine, SearchLimits, SearchResult

ROOT = Path(__file__).resolve().parents[1]
STOP = ctypes.CFUNCTYPE(ctypes.c_int)
INFO = ctypes.CFUNCTYPE(None, ctypes.c_char_p)


@lru_cache(maxsize=1)
def _library():
    try:
        return _load_library()
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        logging.getLogger(__name__).warning('C++ core unavailable; using Python: %s', error)
        return None


def _load_library():
    directory = ROOT / 'native/build'
    if not (directory/'build.json').is_file():
        return None
    manifest = json.loads((directory/'build.json').read_text(encoding='utf-8'))
    name = manifest['binary']
    if Path(name).name != name:
        raise RuntimeError('Invalid native library path')
    path = directory / name
    if not path.is_file():
        raise RuntimeError('Native binary is missing. Run python native/build.py.')
    sources = [ROOT/'native/jellyfish.cpp', ROOT/'native/vendor/chess.hpp']
    if manifest['sources_sha256'] != hashlib.sha256(b''.join(p.read_bytes() for p in sources)).hexdigest():
        raise RuntimeError('C++ sources changed. Run python native/build.py.')
    if manifest['binary_sha256'] != hashlib.sha256(path.read_bytes()).hexdigest():
        raise RuntimeError('C++ binary checksum mismatch. Rebuild the native core.')
    lib = ctypes.CDLL(str(path))
    lib.sc_abi_version.restype = ctypes.c_int
    if lib.sc_abi_version() != 1:
        raise RuntimeError('Unsupported jellyfish C++ ABI')
    lib.sc_create.argtypes = [ctypes.c_int]
    lib.sc_create.restype = ctypes.c_void_p
    lib.sc_destroy.argtypes = [ctypes.c_void_p]
    lib.sc_destroy.restype = None
    lib.sc_clear.argtypes = [ctypes.c_void_p]
    lib.sc_clear.restype = None
    lib.sc_resize.argtypes = [ctypes.c_void_p, ctypes.c_int]
    lib.sc_resize.restype = ctypes.c_int
    lib.sc_search.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p,
                             ctypes.c_char_p, ctypes.c_double, ctypes.c_double, ctypes.c_int,
                             ctypes.c_uint64, STOP, INFO, ctypes.c_int, ctypes.c_char_p, ctypes.c_size_t]
    lib.sc_search.restype = ctypes.c_int
    lib.sc_perft.argtypes = [ctypes.c_char_p, ctypes.c_int]
    lib.sc_perft.restype = ctypes.c_int64
    lib.sc_evaluate.argtypes = [ctypes.c_char_p]
    lib.sc_evaluate.restype = ctypes.c_int
    lib.sc_legal.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t]
    lib.sc_legal.restype = ctypes.c_int
    return lib


def native_available() -> bool:
    return _library() is not None


def _validate(board):
    if type(board) is not chess.Board or board.chess960 or not board.is_valid():
        raise ValueError('Нужна корректная позиция обычных шахмат.')


def _record(text, position, root_moves=None):
    fields = text.decode('ascii').split()
    if len(fields) < 5:
        raise RuntimeError('Invalid native result')
    score, depth, nodes = map(int, fields[:3])
    line = tuple(chess.Move.from_uci(word) for word in fields[5:])
    replay = position.copy(stack=False)
    for move in line:
        if move not in replay.legal_moves:
            raise RuntimeError('Native core returned an illegal variation')
        replay.push(move)
    move = line[0] if line else None
    if move is None and position.outcome(claim_draw=False) is None:
        raise RuntimeError('Native core returned no move in a playable position')
    if root_moves is not None and move is not None and move not in root_moves:
        raise RuntimeError('Native core ignored root move restriction')
    return SearchResult(move, score, depth, nodes, float(fields[3]), line, bool(int(fields[4])))


class NativeEngine:
    """C++ search owns its board/cache; ctypes releases the GIL while it runs."""
    backend = 'cpp'

    def __init__(self, hash_mb=32, *, selective=True):
        self._lib = _library()
        if self._lib is None:
            raise RuntimeError('Build the C++ core first: python native/build.py')
        if not 1 <= hash_mb <= 1024:
            raise ValueError('Hash должен быть от 1 до 1024 МБ.')
        self._handle = self._lib.sc_create(hash_mb)
        if not self._handle:
            raise MemoryError('Could not allocate the native search cache')
        self._finalizer = weakref.finalize(self, self._lib.sc_destroy, self._handle)
        self._lock = threading.Lock()
        self.selective = selective

    def clear(self):
        with self._lock:
            self._lib.sc_clear(self._handle)

    def set_hash_size(self, hash_mb):
        if not 1 <= hash_mb <= 1024:
            raise ValueError('Hash должен быть от 1 до 1024 МБ.')
        with self._lock:
            if self._lib.sc_resize(self._handle, hash_mb):
                raise MemoryError('Could not resize the native search cache')

    def search(self, position, limits=None, *, stop_event=None, on_iteration=None,
               book_hints=None, root_moves=None):
        _validate(position)
        limits = limits or SearchLimits()
        if root_moves is not None and (not root_moves or any(m not in position.legal_moves for m in root_moves)):
            raise ValueError('searchmoves должен содержать только легальные ходы.')
        if not self._lock.acquire(blocking=False):
            raise RuntimeError('Only one search at a time is allowed per engine')
        event = stop_event if stop_event is not None else threading.Event()
        errors = []

        @STOP
        def stop():
            return int(event.is_set() or bool(errors))

        @INFO
        def progress(text):
            if on_iteration is not None and not errors:
                try:
                    on_iteration(_record(text, position, root_moves))
                except BaseException as error:
                    errors.append(error)

        try:
            root = position.root()
            moves = ' '.join(m.uci() for m in position.move_stack).encode('ascii')
            restricted = ' '.join(m.uci() for m in root_moves).encode('ascii') if root_moves else b''
            hints = book_hints or {}
            book = ' '.join(f'{m.uci()}:{float(hints[m])}' for m in hints
                            if m in position.legal_moves and math.isfinite(hints[m])).encode('ascii')
            output = ctypes.create_string_buffer(8192)
            status = self._lib.sc_search(self._handle, root.fen(en_passant='fen').encode('ascii'),
                                         moves, restricted, book, limits.time_limit or 0,
                                         limits.soft_time_limit or 0, limits.max_depth or 0,
                                         min(limits.node_limit or 0, 2**64-1), stop, progress,
                                         int(self.selective), output, len(output))
            if errors:
                raise errors[0]
            if status:
                raise RuntimeError(output.value.decode('utf-8', errors='replace') or 'Native search failed')
            return _record(output.value, position, root_moves)
        finally:
            self._lock.release()


SearchEngine = PythonEngine | NativeEngine


def create_engine(hash_mb=32, *, selective=True) -> SearchEngine:
    mode = os.environ.get('JELLYFISH_BACKEND', os.environ.get('SIMPLE_CAT_BACKEND', 'auto'))
    if mode not in ('auto', 'python', 'cpp'):
        raise ValueError('JELLYFISH_BACKEND must be auto, python, or cpp')
    if mode != 'python' and native_available():
        return NativeEngine(hash_mb, selective=selective)
    if mode == 'cpp':
        raise RuntimeError('C++ backend requested but not built')
    return PythonEngine(hash_mb, selective=selective)
