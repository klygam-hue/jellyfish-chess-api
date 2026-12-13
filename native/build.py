"""Build the optional C++ core. Does not download anything or modify PATH."""
from pathlib import Path
import hashlib
import json
import os
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
NAME = 'jellyfish_native.dll' if os.name == 'nt' else 'libjellyfish_native.so'
BUILD_REVISION = 4


def build():
    output = ROOT / 'native/build'
    output.mkdir(exist_ok=True)
    local_zig = ROOT / 'tools/cpp-toolchain/ziglang' / ('zig.exe' if os.name == 'nt' else 'zig')
    compiler = next((shutil.which(c) for c in ['g++', 'clang++'] if shutil.which(c)), None)
    if os.name == 'nt' and local_zig.is_file():
        compiler = None
    command = [compiler] if compiler else [str(local_zig), 'c++'] if local_zig.is_file() else None
    if command is None:
        raise SystemExit('Install a C++17 compiler, or Zig under tools/cpp-toolchain/ziglang.')
    files = [ROOT/'native/jellyfish.cpp', ROOT/'native/vendor/chess.hpp']
    source_hash = hashlib.sha256(b''.join(p.read_bytes() for p in files)).hexdigest()
    target = output / (Path(NAME).stem + '_' + source_hash[:12] + f'_r{BUILD_REVISION}' + Path(NAME).suffix)
    manifest = output/'build.json'
    if manifest.is_file() and target.is_file():
        try:
            previous = json.loads(manifest.read_text(encoding='utf-8'))
            if (previous.get('build_revision') == BUILD_REVISION and previous.get('binary') == target.name and previous.get('sources_sha256') == source_hash
                    and previous.get('binary_sha256') == hashlib.sha256(target.read_bytes()).hexdigest()):
                print('Already built:', target)
                return
        except (ValueError, OSError):
            pass
    args = ['-std=c++17', '-O3', '-DNDEBUG', '-shared', str(ROOT / 'native/jellyfish.cpp'), '-o', str(target)]
    if os.name != 'nt':
        args += ['-fPIC', '-pthread']
    elif local_zig.is_file() and compiler is None:
        args += ['-target', 'x86_64-windows-gnu', '-lucrtbase']
    env = dict(os.environ)
    env['ZIG_GLOBAL_CACHE_DIR'] = str(ROOT / 'data/cache/zig')
    print('Compiler:', ' '.join(command), flush=True)
    subprocess.run(command + args, cwd=ROOT, env=env, check=True)
    (output/'build.json').write_text(json.dumps({
        'abi': 1, 'build_revision': BUILD_REVISION, 'compiler': command, 'flags': args,
        'binary': target.name, 'sources_sha256': source_hash,
        'binary_sha256': hashlib.sha256(target.read_bytes()).hexdigest()
    }, indent=2) + '\n', encoding='utf-8')
    print('Built:', target)


if __name__ == '__main__':
    build()
