# jellyfish chess engine and API

jellyfish is a chess engine with terminal play, UCI support, and a stateless HTTP/JSON API. Rust handles the interface, position history, and legal-move validation. The native C++ search shares its transposition table across workers. An analysis request can return the position's evaluation, a strategic goal, and the best move with the corresponding line, plus a review of up to five candidate moves and five opposing replies.

Jellyfish uses its own search with an incremental neural evaluator. The executable embeds the [Akimbo 1.0.0 weights](THIRD_PARTY.md) and updates the hidden layer for changed pieces from each king's perspective. Positions with at most three pieces use the classical evaluator. Rebuild both the executable and native library when upgrading.

## Run locally

Install Rust and a C compiler for the bundled SQLite library, plus a C++17 compiler for the engine. Run these commands from the repository root.

```sh
cargo run --locked --release --manifest-path rust-api/Cargo.toml -- build-native
cargo run --locked --release --manifest-path rust-api/Cargo.toml
```

The release was tested on Windows with Rust 1.100.1 and Zig. The native build supports Zig installed at `tools/cpp-toolchain/ziglang`. A standalone Zig installation on `PATH` is also supported. Add `--tune-native` to `build-native` to optimize the native library for the current machine.

The server listens on `http://127.0.0.1:8796` by default. Change the port with `--port`, or set `--engine-dir` to a trusted directory containing the native library and `build.json`. The server verifies the library checksum and ABI at startup.

## Play and analyze

```sh
cargo run --locked --release --manifest-path rust-api/Cargo.toml -- play --color white
cargo run --locked --release --manifest-path rust-api/Cargo.toml -- analyze --moves e4 e5 --depth 8 --json
cargo run --locked --release --manifest-path rust-api/Cargo.toml -- analyze --depth 24 --depth-only --json
cargo run --locked --release --manifest-path rust-api/Cargo.toml -- import --file games.pgn
```

In a UCI-compatible chess program, use the built executable with the `uci` argument. Windows users can select `uci.bat` when their chess program accepts batch launchers. For deep searches, the default is one worker per physical core, up to 64 and within the process CPU limits. Use `JELLYFISH_SEARCH_THREADS` for the HTTP server, the UCI `Threads` option, or `--threads N` for terminal play and analysis. Exact node limits use one worker. Normal finite searches include the continuation review. UCI infinite and exact-node searches retain their original search behavior.

## Monthly Windows releases

The [monthly workflow](.github/workflows/monthly.yml) runs at 06:17 Europe/Paris on the first day of each month. The first deployment also runs the workflow. Use **Actions → Monthly Jellyfish release → Run workflow** on main to retry. An existing published tag such as v2027.01 skips that month.

Each build restores the last compatible accepted evaluation from the previous monthly release, runs the test suite, plays 48 training games and checks the candidate over 24 opening pairs. The Windows x64 ZIP includes the current validated evaluation. When the candidate misses the promotion threshold, the release notes identify the retained evaluation. Each release includes a training report and SHA-256 checksums. The packaging script tests a forced mate using the extracted archive before publication.

## Self-play training

```sh
cargo run --locked --release --manifest-path rust-api/Cargo.toml -- train --games 24 --pairs 24 --nodes 20000 --rounds 1
```

The network stays fixed. Training learns eight additive corrections for pawn structure, piece placement, mobility, and king safety in the middlegame and endgame. Each round generates positions in self-play, fits an evaluation candidate to the engine's search scores and finished game outcomes, then plays a separate match against the active profile. Both profiles use equal node budgets. Each validation opening is played twice with reversed colors. Games that reach the ply cap are reported as unfinished. A candidate is promoted only with at least half the pairs completed, at least 55% of the finished-game points, and a one-sided paired sign-test result of `p <= 0.05`.

The last line of each round is a JSON report. Accepted profiles are saved to `data/evaluation.sqlite3` and loaded when Jellyfish next starts. Cached analyses are isolated by evaluation profile. `JELLYFISH_TRAINING_DB` sets a separate database path. Use `train --help` for the node budget, game count, seed, and other settings. The match measures the candidate against the current Jellyfish profile.

## Requests

| Method and path | Response |
| --- | --- |
| `GET /v1/health` | Service status and API version |
| `POST /v1/plan` | Position, static evaluation, and positional plan |
| `POST /v1/analyze` | Plan plus best move, score, principal variation, and search statistics |

Send `Content-Type: application/json` with every POST request.

| JSON field | Accepted values |
| --- | --- |
| `fen` | A six-field FEN for standard chess or `"startpos"`, the default |
| `moves` | Up to 512 legal moves from that position as UCI or SAN strings. The default is `[]`. Replay preserves repetition history. |
| `request_id` | An optional printable string of 1–64 characters. The API echoes it or generates an ID. |
| `time_ms` | Total search time from 50 to 10,000 milliseconds, including the review. The default is 1,000. Send `null` for depth-only analysis, which can take a long time. Applies to `/v1/analyze`. |
| `max_depth` | Maximum search depth from 1 to 380 plies. Send `null` for Auto, or omit the field to use 64 (24 for depth-only analysis). Applies to `/v1/analyze`. |

```sh
curl -sS http://127.0.0.1:8796/v1/analyze \
  -H 'Content-Type: application/json' \
  -d '{"request_id":"opening-001","moves":["e4","e7e5"],"time_ms":1000,"max_depth":8}'
```

On Windows PowerShell, the same request can be sent with:

```powershell
Invoke-RestMethod -Uri http://127.0.0.1:8796/v1/analyze -Method Post `
    -ContentType application/json `
    -Body '{"request_id":"opening-001","moves":["e4","e7e5"],"time_ms":1000,"max_depth":8}'
```

## Responses

`POST /v1/plan` with `{"fen":"7k/8/8/4P3/8/8/8/K7 w - - 0 25","request_id":"endgame-001"}` returns a plan like this. The example shows just the plan and the request ID:

```json
{
  "request_id": "endgame-001",
  "plan": {
    "goal": "advance_passed_pawn",
    "description": "Advance a passed pawn toward promotion.",
    "candidates": [{"uci": "e5e6", "san": "e6"}]
  }
}
```

- `position` contains the resulting `fen`, `turn`, `in_check`, `result`, and `termination`. An ongoing game has `null` for `result` and `termination`. The API treats claimable draws as terminal, as the playing bot does.
- `static_evaluation` gives the engine score from the side to move before search. Scores are `{"type":"cp","value":35}` in centipawns or `{"type":"mate","plies":3,"winner":"white"}`. Positive centipawn scores favor the side to move. Mate distances count half-moves.
- `plan` gives one strategic goal and up to five legal candidates. Its candidates can be empty in tactical positions. On terminal positions `plan` is `null`.
- `search` appears on `/v1/analyze`. It contains `best_move`, `score`, `variation`, `depth`, `max_depth`, `nodes`, `elapsed_ms`, and `stopped`. `depth` is the last completed iteration in plies, and `max_depth` is the requested limit or `null` for Auto. `best_move` and each variation entry contain UCI and SAN strings. Time limits, a forced mate, and stable lines can end the search early. A time-limited search can set `stopped` and return the last completed result or a legal fallback at depth zero. On terminal positions `search` is `null`.

### Continuation review

After the preliminary search, the engine searches up to five distinct legal candidate moves from the current position. It then searches up to five distinct legal opponent replies from the position after the selected move. Every line alternates turns and is evaluated by the same native search. Subsequent restricted-root searches reuse the engine's transposition table. The requested review horizon is twelve full moves (24 plies), capped by `max_depth`.

`search.review` includes `target_depth`, `candidates`, `opponent_position`, and `opponent_replies`. Each line contains its score from the side to move, actual completed depth, legal UCI/SAN variation, nodes, elapsed milliseconds, and stopped status. A time-limited review may finish at shallower depths. Fewer legal moves, terminal positions, and proven mates can shorten the review. A principal variation may also be shorter than its completed search depth. The main search statistics include the work from both stages. Use `{"time_ms":null,"max_depth":24}` to request depth-only review without a wall-clock limit, or the terminal command with `--depth 24 --depth-only`.

Errors include `request_id` and an `error` object containing `code` and `message`. HTTP `400` means invalid input, `408` means the body took more than five seconds to arrive, `413` means the request exceeded 32 KiB, and `415` means the content type was incorrect. The server admits up to sixteen simultaneous body reads and two analysis jobs per process. A busy server replies with `429` and `Retry-After`. Every move in the native search result is independently replayed and validated in Rust before it is returned.

## Position memory

jellyfish keeps evaluated positions and completed search/review results in `data/position-memory.sqlite3`. The same position, repetition history, strategic hints, root restrictions, and search depth can reuse an earlier result when the previous calculation meets the requested depth or time budget. A deeper search or a longer time budget can calculate new results. Cached principal variations are checked for legal moves before use. The memory is versioned by the engine checksum, network checksum and active corrections, so a rebuilt engine does not reuse obsolete scores. The database is bounded to approximately 50,000 records and is created automatically. Set `JELLYFISH_MEMORY_PATH` to an alternative database path or `:memory:` for session-only memory. If persistent storage is unavailable, the engine can continue with an in-memory cache.

The API and terminal JSON include `cached` on the main search and reviewed lines. A completely reused analysis reports zero newly searched nodes. Exact-node and infinite UCI searches retain direct search semantics. The native transposition table continues to cache positions within searches.

## Remote access

The default server accepts tokenless requests from the same computer. To accept remote requests, set the `JELLYFISH_API_TOKEN` environment variable to a strong random token of at least 24 printable ASCII characters without spaces, and select the interface with `--host`. Send `Authorization: Bearer <token>` with each request, including health checks. Use HTTPS at your reverse proxy to protect client requests and credentials in transit. A missing or invalid token receives `401`.

## Tests and license

```sh
cargo run --locked --release --manifest-path rust-api/Cargo.toml -- build-native
cargo test --locked --release --manifest-path rust-api/Cargo.toml
```

jellyfish is licensed under GPL-3.0-or-later. See [LICENSE](LICENSE) and [THIRD_PARTY.md](THIRD_PARTY.md) in the source distribution.
