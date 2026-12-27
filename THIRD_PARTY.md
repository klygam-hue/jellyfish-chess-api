# Third-party notices

## C++ rules library

The move generator in `native/vendor/chess.hpp` is Disservin/chess-library (MIT).
Pinned source: https://github.com/Disservin/chess-library/tree/430266434aeb42f19bb5baa84597d671824889ff .
The commit and header checksum are recorded in `native/vendor/source.json`.
The original copyright and license notices remain in the header and
`native/vendor/CHESS_LIBRARY_LICENSE`. The search/evaluator in
`native/jellyfish.cpp` are jellyfish code under GPL-3.0-or-later.

## Optional build toolchain and runtime

Windows builds use Zig 0.17.1 as a C++ compiler; compiler downloads are local
and are not part of this source distribution. Source and compiler license:
https://github.com/ziglang/zig/tree/0.17.1 (MIT).
Runtime notices from its libc++, libc++abi, libunwind, and mingw-w64 distribution
are retained under `native/vendor/runtime-licenses/` for binaries linking them.
Other compilers may link different runtimes; retain their applicable notices
when distributing compiled libraries.

## Rust API dependencies

The Rust API uses [Axum](https://github.com/tokio-rs/axum) and [Tokio](https://github.com/tokio-rs/tokio), both under the MIT license. It uses [Shakmaty](https://github.com/niklasf/shakmaty) under GPL-3.0-or-later for chess rules and notation. The pinned dependencies and versions are listed in rust-api/Cargo.lock. Dependencies retain the licenses and notices in their respective published source packages.

## Akimbo neural network

The embedded file `native/vendor/akimbo-v1.bin` contains the unmodified
[Akimbo 1.0.0 weights](https://github.com/jw1912/akimbo/blob/3bfea08c8c56c462a28cb1f3b76a442938e8085f/resources/net.bin).
Copyright (c) 2023 Jamie Whiting. The [MIT license](native/vendor/AKIMBO_LICENSE)
is included with the source and Windows releases.
SHA-256 `427ec8722bbadc8799c0b1d6a9bce725d4fe17df0a706bff17bab067466e4139`.
