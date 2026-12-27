// SPDX-License-Identifier: GPL-3.0-or-later
#include "vendor/chess.hpp"
#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstring>
#include <functional>
#include <limits>
#include <memory>
#include <mutex>
#include <sstream>
#include <stdexcept>
#include <string>
#include <system_error>
#include <thread>
#include <unordered_map>
#include <vector>

#ifdef _WIN32
#define SC_API extern "C" __declspec(dllexport)
#else
#define SC_API extern "C" __attribute__((visibility("default")))
#endif

namespace jellyfish
{
    using namespace chess;
    using Clock = std::chrono::steady_clock;
    constexpr int MATE = 30000, MATE_THRESHOLD = 29000, INF = 32000, MAX_PLY = 381;
    static_assert(MAX_PLY <= 65535 && MAX_PLY < MATE - MATE_THRESHOLD);
    constexpr int EXACT = 0, LOWER = 1, UPPER = 2;
    constexpr int MAX_THREADS = 128;
    constexpr int MG[] = {100, 325, 340, 500, 975, 0};
    constexpr int EG[] = {120, 305, 325, 525, 950, 0};
    constexpr int PHASE[] = {0, 1, 1, 2, 4, 0};
    using StopCallback = int (*)();
    using InfoCallback = void (*)(const char *);

    uint64_t mix(uint64_t x)
    {
        x += 0x9e3779b97f4a7c15ULL;
        x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ULL;
        x = (x ^ (x >> 27)) * 0x94d049bb133111ebULL;
        return x ^ (x >> 31);
    }

    struct Tables
    {
        int mg[6][64]{}, eg[6][64]{};
        uint64_t files[8]{}, adjacent[8]{}, passed[2][64]{}, shelter[2][64]{};
        Tables()
        {
            for (int sq = 0; sq < 64; ++sq)
            {
                int f = sq % 8, r = sq / 8;
                double center = 7 - (std::abs(2 * f - 7) + std::abs(2 * r - 7)) / 2.0;
                mg[0][sq] = int(r * 7 + center * 5);
                eg[0][sq] = int(r * 12 + center * 3);
                mg[1][sq] = int(center * 14 - (r == 0 ? 12 : 0));
                eg[1][sq] = int(center * 10);
                mg[2][sq] = int(center * 7 + r * 2);
                eg[2][sq] = int(center * 7);
                mg[3][sq] = (r == 6 ? 20 : 0) + int(center * 2);
                eg[3][sq] = int(center * 4);
                mg[4][sq] = int(center * 3 - r * 2);
                eg[4][sq] = int(center * 6);
                mg[5][sq] = ((r == 0 && (f == 1 || f == 2 || f == 6)) ? 28 : 0) - int(center * 10 + r * 8);
                eg[5][sq] = int(center * 14);
                files[f] |= 1ULL << sq;
                for (int other = 0; other < 64; ++other)
                {
                    if (std::abs(other % 8 - f) > 1)
                        continue;
                    if (other / 8 > r)
                        passed[0][sq] |= 1ULL << other;
                    if (other / 8 < r)
                        passed[1][sq] |= 1ULL << other;
                }
                for (int file = std::max(0, f - 1); file <= std::min(7, f + 1); ++file)
                {
                    if (r < 7)
                        shelter[0][sq] |= 1ULL << ((r + 1) * 8 + file);
                    if (r > 0)
                        shelter[1][sq] |= 1ULL << ((r - 1) * 8 + file);
                }
            }
            for (int f = 0; f < 8; ++f)
                adjacent[f] = (f ? files[f - 1] : 0) | (f < 7 ? files[f + 1] : 0);
        }
    };
    const Tables tables;

    int popcount(uint64_t b) { return Bitboard(b).count(); }

    bool insufficient(const Board &board)
    {
        if (board.pieces(PieceType::PAWN) || board.pieces(PieceType::ROOK) || board.pieces(PieceType::QUEEN))
            return false;
        if (board.pieces(PieceType::KNIGHT))
            return board.occ().count() == 3;
        const uint64_t bishops = board.pieces(PieceType::BISHOP).getBits();
        constexpr uint64_t light = 0x55aa55aa55aa55aaULL;
        return !(bishops & light) || !(bishops & ~light);
    }

    struct PawnScore
    {
        int mg = 0, eg = 0;
        uint64_t passed[2]{};
    };

    PawnScore evaluate_pawns(uint64_t white, uint64_t black)
    {
        PawnScore score;
        const uint64_t sides[] = {white, black};
        for (int ci = 0; ci < 2; ++ci)
        {
            const uint64_t pawns = sides[ci], enemy_pawns = sides[ci ^ 1];
            const int count = popcount(pawns);
            int mg = MG[0] * count, eg = EG[0] * count;
            auto pieces = Bitboard(pawns);
            while (pieces)
            {
                const Square sq = pieces.pop();
                const int s = sq.index(), relative = ci == 0 ? s : s ^ 56;
                const int r = relative / 8;
                mg += tables.mg[0][relative];
                eg += tables.eg[0][relative];
                if (!(pawns & tables.adjacent[s % 8]))
                {
                    mg -= 14;
                    eg -= 12;
                }
                if (!(enemy_pawns & tables.passed[ci][s]))
                {
                    score.passed[ci] |= 1ULL << s;
                    mg += r * r * 2;
                    eg += r * r * 5;
                    if (pawns & attacks::pawn(Color(ci ^ 1), sq).getBits())
                    {
                        mg += r * 3;
                        eg += r * 6;
                    }
                }
            }
            uint64_t occupied_files = pawns | (pawns >> 32);
            occupied_files |= occupied_files >> 16;
            occupied_files |= occupied_files >> 8;
            const int doubled = count - popcount(occupied_files & 0xff);
            mg -= doubled * 14;
            eg -= doubled * 20;
            const int sign = ci == 0 ? 1 : -1;
            score.mg += sign * mg;
            score.eg += sign * eg;
        }
        return score;
    }

    enum EvalTerm { MATERIAL, PAWNS, PLACEMENT, MOBILITY, KING, TERM_COUNT };
    constexpr size_t WEIGHT_COUNT = 2 * (TERM_COUNT - 1);
    using Weights = std::array<int, WEIGHT_COUNT>;

    struct Tapered
    {
        int mg = 0, eg = 0;
    };

    struct Evaluation
    {
        std::array<Tapered, TERM_COUNT> terms{};
        int phase = 0, ending = 0, sign = 1;

        int feature(size_t index) const
        {
            const auto term = terms[1 + index / 2];
            return index % 2 == 0 ? term.mg * phase : term.eg * (24 - phase);
        }

        int score(const Weights &weights) const
        {
            int numerator = 100 * (terms[MATERIAL].mg * phase + terms[MATERIAL].eg * (24 - phase));
            for (size_t i = 0; i < WEIGHT_COUNT; ++i)
                numerator += (100 + weights[i]) * feature(i);
            constexpr int denominator = 2400;
            const int tapered = numerator >= 0 ? numerator / denominator : -((-numerator + denominator - 1) / denominator);
            return sign * (tapered + ending) + 10;
        }
    };

    struct SideTerms
    {
        Color color;
        Bitboard occupied, mobility_mask, attacked;
        uint64_t pawns, enemy_pawns;
        std::array<Tapered, TERM_COUNT> terms{};
        int phase = 0;

        template<PieceType::underlying role>
        void add(const Board &board)
        {
            constexpr int pt = static_cast<int>(role);
            auto pieces = board.pieces(PieceType(role), color);
            const int count = pieces.count();
            phase += PHASE[pt] * count;
            terms[MATERIAL].mg += MG[pt] * count;
            terms[MATERIAL].eg += EG[pt] * count;
            if constexpr (pt == 2)
            {
                if (count >= 2)
                {
                    terms[PLACEMENT].mg += 30;
                    terms[PLACEMENT].eg += 45;
                }
            }
            while (pieces)
            {
                const Square sq = pieces.pop();
                const int s = sq.index(), relative = color == Color::WHITE ? s : s ^ 56;
                terms[PLACEMENT].mg += tables.mg[pt][relative];
                terms[PLACEMENT].eg += tables.eg[pt][relative];
                const Bitboard a = pt == 1 ? attacks::knight(sq) : pt == 2 ? attacks::bishop(sq, occupied)
                                                         : pt == 3   ? attacks::rook(sq, occupied)
                                                                     : attacks::queen(sq, occupied);
                attacked |= a;
                const int mobility = (a & mobility_mask).count();
                terms[MOBILITY].mg += mobility * (pt <= 2 ? 4 : 2);
                terms[MOBILITY].eg += mobility * 3;
                if constexpr (pt == 1)
                {
                    if (relative / 8 >= 3 && relative / 8 <= 5 && (pawns & attacks::pawn(~color, sq).getBits())
                        && !(enemy_pawns & tables.passed[int(color)][s] & ~tables.files[s % 8]))
                    {
                        terms[PLACEMENT].mg += 22;
                        terms[PLACEMENT].eg += 10;
                    }
                }
                if constexpr (pt == 3)
                {
                    if (!(pawns & tables.files[s % 8]))
                    {
                        terms[PLACEMENT].mg += enemy_pawns & tables.files[s % 8] ? 12 : 25;
                        terms[PLACEMENT].eg += 10;
                    }
                }
            }
        }
    };

    Evaluation evaluate_terms(const Board &board, const PawnScore &pawn_score)
    {
        Evaluation result;
        result.sign = board.sideToMove() == Color::WHITE ? 1 : -1;
        const int pawn_difference = board.pieces(PieceType::PAWN, Color::WHITE).count() - board.pieces(PieceType::PAWN, Color::BLACK).count();
        result.terms[MATERIAL] = {MG[0] * pawn_difference, EG[0] * pawn_difference};
        result.terms[PAWNS] = {pawn_score.mg - result.terms[MATERIAL].mg, pawn_score.eg - result.terms[MATERIAL].eg};
        const auto occupied = board.occ();
        Bitboard attacked[2]{}, king_ring[2]{};
        for (int ci = 0; ci < 2; ++ci)
        {
            Color color(ci);
            uint64_t enemy = board.us(~color).getBits();
            uint64_t pawns = board.pieces(PieceType::PAWN, color).getBits();
            uint64_t enemy_pawns = board.pieces(PieceType::PAWN, ~color).getBits();
            const auto king = board.kingSq(color);
            king_ring[ci] = attacks::king(king);
            const Bitboard initial_attacks = king_ring[ci] | (ci == 0
                ? attacks::pawnLeftAttacks<Color::WHITE>(Bitboard(pawns)) | attacks::pawnRightAttacks<Color::WHITE>(Bitboard(pawns))
                : attacks::pawnLeftAttacks<Color::BLACK>(Bitboard(pawns)) | attacks::pawnRightAttacks<Color::BLACK>(Bitboard(pawns)));
            SideTerms terms{color, occupied, ~board.us(color), initial_attacks, pawns, enemy_pawns};
            terms.add<PieceType::KNIGHT>(board);
            terms.add<PieceType::BISHOP>(board);
            terms.add<PieceType::ROOK>(board);
            terms.add<PieceType::QUEEN>(board);
            const int relative_king = ci == 0 ? king.index() : king.index() ^ 56;
            terms.terms[KING].mg += tables.mg[5][relative_king];
            terms.terms[KING].eg += tables.eg[5][relative_king];
            terms.terms[KING].mg += 12 * popcount(pawns & tables.shelter[ci][king.index()]);
            auto blocked = Bitboard(pawn_score.passed[ci] & (ci == 0 ? enemy >> 8 : enemy << 8));
            while (blocked)
            {
                const int square = blocked.pop();
                terms.terms[PAWNS].eg -= 4 * ((ci == 0 ? square : square ^ 56) / 8);
            }
            attacked[ci] = terms.attacked;
            const int sign = ci == 0 ? 1 : -1;
            for (size_t i = 0; i < TERM_COUNT; ++i)
            {
                result.terms[i].mg += sign * terms.terms[i].mg;
                result.terms[i].eg += sign * terms.terms[i].eg;
            }
            result.phase += terms.phase;
        }
        result.terms[KING].mg += 9 * ((king_ring[1] & attacked[0]).count() - (king_ring[0] & attacked[1]).count());
        result.phase = std::min(24, result.phase);
        if (occupied.count() == 3)
        {
            const auto majors = board.pieces(PieceType::ROOK) | board.pieces(PieceType::QUEEN);
            if (majors)
            {
                const Color attacker = (majors & board.us(Color::WHITE)) ? Color::WHITE : Color::BLACK;
                const auto friendly = board.kingSq(attacker), enemy = board.kingSq(~attacker);
                const int file = enemy.index() % 8, rank = enemy.index() / 8;
                const int edge = std::min({file, 7 - file, rank, 7 - rank});
                const int bonus = 40 * (3 - edge) + 16 * (7 - Square::distance(friendly, enemy));
                result.ending = attacker == Color::WHITE ? bonus : -bonus;
            }
        }
        return result;
    }

    Evaluation evaluate_terms(const Board &board)
    {
        return evaluate_terms(board, evaluate_pawns(board.pieces(PieceType::PAWN, Color::WHITE).getBits(),
                                                    board.pieces(PieceType::PAWN, Color::BLACK).getBits()));
    }

    Weights read_weights(const int *data, size_t count)
    {
        if (!data || count != WEIGHT_COUNT)
            throw std::invalid_argument("Invalid evaluation weights");
        Weights weights;
        for (size_t i = 0; i < count; ++i)
        {
            if (data[i] < -40 || data[i] > 40)
                throw std::invalid_argument("Evaluation weight out of range");
            weights[i] = data[i];
        }
        return weights;
    }

    namespace neural
    {
        constexpr int width = 1024;
        using Layer = std::array<int16_t, width>;
        struct alignas(64) Network
        {
            Layer input[4 * 768];
            Layer bias;
            Layer output[2];
            int16_t offset;
        };
        static_assert(sizeof(Network) == 6297664);
        std::once_flag initialized;
        Network network;
        std::atomic<bool> enabled{false};

        struct alignas(64) Perspective
        {
            Layer hidden;
            uint64_t previous[12]{};
            bool ready = false;
        };

        struct Cache
        {
            Perspective state[2][8];

            const Layer &update(const Board &board, int side)
            {
                const int vertical = side * 56;
                const int king = board.kingSq(Color(side)).index() ^ vertical;
                const bool mirror = (king & 7) >= 4;
                const int flip = vertical ^ (mirror ? 7 : 0);
                const int home = king ^ (mirror ? 7 : 0);
                const int bucket = home >= 16 ? 3 : home >= 8 ? 2 : home / 2;
                auto &entry = state[side][bucket + 4 * mirror];
                if (!entry.ready)
                {
                    entry.hidden = network.bias;
                    entry.ready = true;
                }
                for (int piece = 0; piece < 12; ++piece)
                {
                    const auto bits = board.pieces(PieceType(static_cast<PieceType::underlying>(piece % 6)), Color(piece / 6)).getBits();
                    auto changed = Bitboard(bits ^ entry.previous[piece]);
                    if (!changed)
                        continue;
                    entry.previous[piece] = bits;
                    const int base = bucket * 768 + ((piece / 6) ^ side) * 384 + (piece % 6) * 64;
                    while (changed)
                    {
                        const int square = changed.pop();
                        const auto &row = network.input[base + (square ^ flip)];
                        if (bits & (1ULL << square))
                            for (int i = 0; i < width; ++i)
                                entry.hidden[i] += row[i];
                        else
                            for (int i = 0; i < width; ++i)
                                entry.hidden[i] -= row[i];
                    }
                }
                return entry.hidden;
            }
        };

        int dot(const Layer &layer, const Layer &weights)
        {
            int sum = 0;
            for (int i = 0; i < width; ++i)
            {
                const int activation = std::clamp<int>(layer[i], 0, 255);
                sum += activation * activation * weights[i];
            }
            return sum;
        }

        int score(const Board &board)
        {
            thread_local Cache cache{};
            const int us = int(board.sideToMove());
            const int sum = dot(cache.update(board, us), network.output[0]) +
                            dot(cache.update(board, us ^ 1), network.output[1]);
            const int value = (sum / 255 + network.offset) * 400LL / (255 * 64);
            return std::clamp(value, -20000, 20000);
        }
    }

    int position_score(const Board &board, const Evaluation &terms, const Weights &weights)
    {
        if (!neural::enabled.load(std::memory_order_acquire) || board.occ().count() <= 3)
            return terms.score(weights);
        return neural::score(board) + terms.score(weights) - terms.score({});
    }


    Board load_board(const char *fen)
    {
        Board board;
        if (!fen || !board.setFen(fen) || board.pieces(PieceType::KING, Color::WHITE).count() != 1 || board.pieces(PieceType::KING, Color::BLACK).count() != 1)
            throw std::invalid_argument("Invalid standard chess FEN");
        return board;
    }

    Movelist parse_moves(const Board &board, const char *text)
    {
        Movelist result;
        std::istringstream input(text ? text : "");
        std::string word;
        while (input >> word)
        {
            auto move = uci::uciToMove(board, word);
            if (!board.isLegal(move))
                throw std::invalid_argument("Illegal root move");
            if (std::find(result.begin(), result.end(), move) == result.end())
                result.add(move);
        }
        return result;
    }

    struct Entry
    {
        int score = 0, depth = -1, bound = EXACT;
        Move move{Move::NO_MOVE};
    };
    struct Slot
    {
        std::atomic<uint64_t> data{0}, signature{0};
    };

    struct EvaluationEntry
    {
        uint64_t key = 0;
        int score = INF;
    };

    struct PawnEntry
    {
        uint64_t white = 0, black = 0;
        PawnScore score;
    };

    class Cache
    {
        const size_t count;
        std::unique_ptr<Slot[]> slots;

        static size_t capacity(int mb)
        {
            if (mb < 1 || mb > 1024)
                throw std::invalid_argument("Hash must be 1..1024 MB");
            size_t size = 1;
            while (size * 2 <= size_t(mb) * 1024 * 1024 / sizeof(Slot))
                size *= 2;
            return size;
        }

    public:
        explicit Cache(int mb) : count(capacity(mb)), slots(std::make_unique<Slot[]>(count)) {}

        Entry read(uint64_t hash) const
        {
            const auto &slot = slots[hash & (count - 1)];
            const uint64_t data = slot.data.load(std::memory_order_relaxed);
            if (!data || (slot.signature.load(std::memory_order_relaxed) ^ data) != hash)
                return {};
            return {int((data >> 16) & 0xffff) - MATE, int((data >> 32) & 0xffff) - 1,
                    int(data >> 48), Move(uint16_t(data))};
        }

        void write(uint64_t hash, int score, int depth, int bound, Move move)
        {
            auto &slot = slots[hash & (count - 1)];
            if (depth < read(hash).depth)
                return;
            const uint64_t data = uint64_t(move.move()) | (uint64_t(score + MATE) << 16)
                                  | (uint64_t(depth + 1) << 32) | (uint64_t(bound) << 48);
            slot.signature.store(hash ^ data, std::memory_order_relaxed);
            slot.data.store(data, std::memory_order_relaxed);
        }

        void clear()
        {
            for (size_t i = 0; i < count; ++i)
                slots[i].data.store(0, std::memory_order_relaxed);
        }
    };

    struct Stopped
    {
    };

    struct Result
    {
        int score = 0, depth = 0;
        uint64_t nodes = 0;
        bool stopped = false;
        std::vector<Move> line;
    };

    struct Helpers
    {
        std::atomic<bool> done{false};
        std::vector<Result> results;
        std::vector<std::thread> threads;
        explicit Helpers(int count) : results(count) { threads.reserve(count); }
        void join()
        {
            done.store(true, std::memory_order_relaxed);
            for (auto &thread : threads)
                if (thread.joinable())
                    thread.join();
        }
        ~Helpers() { join(); }
    };

    struct Engine
    {
        std::unique_ptr<Cache> storage;
        Cache *tt = nullptr;
        const Weights weights;
        Board board;
        uint64_t nodes = 0, max_nodes = 0, signature = 0;
        std::array<std::vector<Move>, MAX_PLY + 2> pv;
        std::array<std::array<Move, 2>, MAX_PLY + 2> killers;
        std::vector<Movelist> move_lists = std::vector<Movelist>(MAX_PLY);
        using RankedMoves = std::array<uint64_t, constants::MAX_MOVES>;
        std::vector<RankedMoves> ranked_lists = std::vector<RankedMoves>(MAX_PLY);
        std::vector<EvaluationEntry> evaluations = std::vector<EvaluationEntry>(32768);
        std::vector<PawnEntry> pawn_cache = std::vector<PawnEntry>(4096);
        Movelist promotion_moves;
        int history[2][64][64]{};
        struct OrderingEntry
        {
            uint64_t position = 0;
            Move move{Move::NO_MOVE};
        };
        std::vector<OrderingEntry> ordering = std::vector<OrderingEntry>(65536);

        void update_history(Move move, int bonus)
        {
            int &value = history[int(board.sideToMove())][move.from().index()][move.to().index()];
            value += bonus - value * std::abs(bonus) / 16384;
        }
        Movelist roots;
        Move root_preference{Move::NO_MOVE};
        std::unordered_map<uint16_t, int> book;
        Clock::time_point started;
        double hard = 0, soft = 0;
        StopCallback stop = nullptr;
        InfoCallback info = nullptr;
        bool selective = true;
        const std::atomic<bool> *done = nullptr;

        explicit Engine(int mb, Weights weights = {}) : weights(weights) { resize(mb); }
        explicit Engine(Cache &cache, Weights weights) : tt(&cache), weights(weights) {}
        void resize(int mb)
        {
            storage = std::make_unique<Cache>(mb);
            tt = storage.get();
        }
        double elapsed() const { return std::chrono::duration<double>(Clock::now() - started).count(); }
        void check(bool force = false)
        {
            if ((max_nodes && nodes >= max_nodes) || ((force || (nodes & 127) == 0) && hard > 0 && elapsed() >= hard) || ((force || (nodes & 511) == 0) && ((stop && stop()) || (done && done->load(std::memory_order_relaxed)))))
                throw Stopped{};
        }
        void visit()
        {
            check();
            ++nodes;
        }
        uint64_t push(Move m)
        {
            const auto previous = signature;
            const auto rights = board.castlingRights();
            const bool en_passant = board.enpassantSq() != Square::NO_SQ;
            board.makeMove<true>(m);
            if (board.halfMoveClock() == 0 || en_passant || !(rights == board.castlingRights()))
                signature = 0;
            signature += mix(board.hash());
            return previous;
        }
        void pop(Move m, uint64_t previous)
        {
            board.unmakeMove(m);
            signature = previous;
        }
        uint64_t key() const
        {
            return board.hash() ^ mix(signature) ^ mix(board.halfMoveClock()) ^ (selective ? 0 : 0x17a8ac9be601ef29ULL);
        }
        bool draw() const
        {
            return board.halfMoveClock() >= 100 || insufficient(board) || board.isRepetition(2);
        }
        int static_score()
        {
            const auto hash = board.hash();
            auto &entry = evaluations[hash & (evaluations.size() - 1)];
            if (entry.key == hash && entry.score != INF)
                return entry.score;
            if (neural::enabled.load(std::memory_order_acquire) && weights == Weights{} && board.occ().count() > 3)
            {
                const int score = neural::score(board);
                entry = {hash, score};
                return score;
            }
            const auto white = board.pieces(PieceType::PAWN, Color::WHITE).getBits();
            const auto black = board.pieces(PieceType::PAWN, Color::BLACK).getBits();
            const auto pawn_key = (white * 0x9e3779b97f4a7c15ULL) ^ (black * 0xd6e8feb86659fd93ULL);
            auto &pawns = pawn_cache[(pawn_key ^ (pawn_key >> 32)) & (pawn_cache.size() - 1)];
            if (pawns.white != white || pawns.black != black)
                pawns = {white, black, evaluate_pawns(white, black)};
            const int score = position_score(board, evaluate_terms(board, pawns.score), weights);
            entry = {hash, score};
            return score;
        }
        static int pack(int value, int ply)
        {
            return value >= MATE_THRESHOLD ? value + ply : value <= -MATE_THRESHOLD ? value - ply
                                                                                    : value;
        }
        static int unpack(int value, int ply)
        {
            return value >= MATE_THRESHOLD ? value - ply : value <= -MATE_THRESHOLD ? value + ply
                                                                                    : value;
        }
        bool losing_capture(Move m) const
        {
            if (m.typeOf() != Move::NORMAL)
                return false;
            const Square target = m.to();
            int balance = MG[int(board.at<PieceType>(target))] - MG[int(board.at<PieceType>(m.from()))];
            if (balance >= 0)
                return false;
            auto occupied = board.occ();
            occupied.clear(m.from().index());
            const Color us = board.sideToMove();
            Color side = ~us;
            const auto fixed = (attacks::pawn(Color::BLACK, target) & board.pieces(PieceType::PAWN, Color::WHITE)) |
                               (attacks::pawn(Color::WHITE, target) & board.pieces(PieceType::PAWN, Color::BLACK)) |
                               (attacks::knight(target) & board.pieces(PieceType::KNIGHT)) |
                               (attacks::king(target) & board.pieces(PieceType::KING));
            const auto diagonal = board.pieces(PieceType::BISHOP) | board.pieces(PieceType::QUEEN);
            const auto straight = board.pieces(PieceType::ROOK) | board.pieces(PieceType::QUEEN);
            for (;;)
            {
                auto attackers = (fixed | (attacks::bishop(target, occupied) & diagonal) |
                                  (attacks::rook(target, occupied) & straight)) & occupied;
                auto available = attackers & board.us(side);
                if (!available)
                    return side == us;
                int role = 0;
                for (; role < 5; ++role)
                {
                    auto candidates = available & board.pieces(PieceType(static_cast<PieceType::underlying>(role)));
                    if (!candidates)
                        continue;
                    occupied.clear(candidates.pop());
                    break;
                }
                if (role == 5)
                    return (attackers & board.us(~side)) ? side == us : side != us;
                balance = -balance - 1 - MG[role];
                if (balance >= 0)
                    return side != us;
                side = ~side;
            }
        }
        int priority(Move m, Move tt_move, int ply) const
        {
            if (m == tt_move)
                return 10000000;
            int promotion = m.typeOf() == Move::PROMOTION ? MG[int(m.promotionType())] : 0;
            if (board.isCapture(m))
            {
                int victim = m.typeOf() == Move::ENPASSANT ? 0 : int(board.at<PieceType>(m.to()));
                return (selective && losing_capture(m) ? -100000 : 1000000) + MG[victim] * 16 - MG[int(board.at<PieceType>(m.from()))] + promotion;
            }
            if (promotion)
                return 900000 + promotion;
            if (m == killers[ply][0])
                return 800000;
            if (m == killers[ply][1])
                return 799999;
            int value = history[int(board.sideToMove())][m.from().index()][m.to().index()];
            if (ply == 0)
            {
                auto found = book.find(m.move());
                if (found != book.end())
                    value += found->second;
            }
            return value;
        }
        void rank_moves(const Movelist &moves, Move tt_move, int ply, RankedMoves &ranked)
        {
            static_assert(constants::MAX_MOVES <= 256);
            for (int i = 0; i < moves.size(); ++i)
            {
                const uint64_t score = uint32_t(priority(moves[i], tt_move, ply)) ^ 0x80000000U;
                ranked[i] = (score << 24) | (uint64_t(constants::MAX_MOVES - 1 - i) << 16) | moves[i].move();
            }
        }
        void ordered(Movelist &moves, Move tt_move, int ply)
        {
            if (moves.size() < 2)
                return;
            auto &ranked = ranked_lists[ply];
            rank_moves(moves, tt_move, ply, ranked);
            std::sort(ranked.begin(), ranked.begin() + moves.size(), std::greater<uint64_t>());
            for (int i = 0; i < moves.size(); ++i)
                moves[i] = Move(uint16_t(ranked[i]));
        }
        Movelist legal() const
        {
            Movelist list;
            movegen::legalmoves(list, board);
            return list;
        }
        void set_pv(int ply, Move m)
        {
            pv[ply] = {m};
            pv[ply].insert(pv[ply].end(), pv[ply + 1].begin(), pv[ply + 1].end());
        }
        int quiescence(int alpha, int beta, int ply, int qdepth)
        {
            visit();
            pv[ply].clear();
            const bool checked = board.inCheck();
            auto &moves = move_lists[ply];
            moves.clear();
            if (checked)
            {
                movegen::legalmoves(moves, board);
                if (moves.empty())
                    return -MATE + ply;
            }
            else if (!movegen::anylegalmoves(board))
                return 0;
            if (draw())
                return 0;
            if (ply >= MAX_PLY - 1)
                return static_score();
            if (!checked)
            {
                int stand = static_score();
                if (stand >= beta)
                    return stand;
                alpha = std::max(alpha, stand);
                if (qdepth >= 16)
                    return alpha;
                const auto side = board.sideToMove();
                const auto promotion_rank = side == Color::WHITE ? 0x00ff000000000000ULL : 0x000000000000ff00ULL;
                if (board.pieces(PieceType::PAWN, side).getBits() & promotion_rank)
                {
                    movegen::legalmoves(promotion_moves, board);
                    for (Move m : promotion_moves)
                        if (board.isCapture(m) || m.typeOf() == Move::PROMOTION)
                            moves.add(m);
                }
                else
                {
                    movegen::legalmoves<movegen::MoveGenType::CAPTURE>(moves, board);
                }
            }
            ordered(moves, Move(Move::NO_MOVE), ply);
            for (Move m : moves)
            {
                if (selective && !checked && alpha > -MATE_THRESHOLD && board.occ().count() > 6 &&
                    losing_capture(m) && board.givesCheck(m) == CheckType::NO_CHECK)
                    continue;
                const auto previous = push(m);
                int score;
                try
                {
                    score = -quiescence(-beta, -alpha, ply + 1, qdepth + 1);
                }
                catch (...)
                {
                    pop(m, previous);
                    throw;
                }
                pop(m, previous);
                if (score >= beta)
                    return score;
                if (score > alpha)
                {
                    alpha = score;
                    set_pv(ply, m);
                }
            }
            return alpha;
        }
        int negamax(int depth, int alpha, int beta, int ply, bool allow_null = true)
        {
            if (depth <= 0)
                return quiescence(alpha, beta, ply, 0);
            visit();
            pv[ply].clear();
            const uint64_t hash = key();
            const Entry entry = tt->read(hash);
            if (ply > 0 && entry.depth >= depth)
            {
                const int score = unpack(entry.score, ply);
                if ((entry.bound == EXACT || (entry.bound == LOWER && score >= beta) || (entry.bound == UPPER && score <= alpha)) && board.isLegal(entry.move))
                {
                    pv[ply].push_back(entry.move);
                    return score;
                }
            }
            auto &moves = move_lists[ply];
            movegen::legalmoves(moves, board);
            bool checked = board.inCheck();
            if (moves.empty())
                return checked ? -MATE + ply : 0;
            if (ply > 0 && draw())
                return 0;
            if (ply >= MAX_PLY - 1)
                return static_score();
            const bool scout = beta == alpha + 1;
            const bool prune = selective && ply > 0 && scout && !checked &&
                               std::abs(beta) < MATE_THRESHOLD && board.halfMoveClock() < 90 &&
                               board.occ().count() > 8 && board.hasNonPawnMaterial(board.sideToMove());
            const int evaluation = prune ? static_score() : 0;
            if (prune && depth <= 7 && evaluation >= beta + 78 * depth)
                return evaluation;
            if (prune && allow_null && depth >= 4 && evaluation >= beta)
            {
                const auto saved = signature;
                board.makeNullMove();
                signature = mix(board.hash()) ^ 0x43fc2136e96a561bULL;
                const int reduction = 3 + depth / 4 + std::min(2, (evaluation - beta) / 200);
                int bound;
                try
                {
                    bound = -negamax(depth - reduction, -beta, 1 - beta, ply + 1, false);
                }
                catch (...)
                {
                    board.unmakeNullMove();
                    signature = saved;
                    throw;
                }
                board.unmakeNullMove();
                signature = saved;
                if (bound >= beta && bound < MATE_THRESHOLD)
                    return bound;
            }
            const bool restricted_root = ply == 0 && roots.size() != moves.size();
            if (ply == 0)
                moves = roots;
            int original_alpha = alpha;
            Move tt_move(Move::NO_MOVE);
            if (entry.depth >= 0 && std::find(moves.begin(), moves.end(), entry.move) != moves.end())
                tt_move = entry.move;
            auto &hint = ordering[board.hash() & (ordering.size() - 1)];
            if (!tt_move.move() && hint.position == board.hash())
                tt_move = hint.move;
            auto &ranked = ranked_lists[ply];
            rank_moves(moves, ply == 0 && root_preference.move() ? root_preference : tt_move, ply, ranked);
            const auto end = ranked.begin() + moves.size();
            const bool defer_sort = beta - alpha == 1 && moves.size() > 1;
            if (defer_sort)
                std::iter_swap(ranked.begin(), std::max_element(ranked.begin(), end));
            else
                std::sort(ranked.begin(), end, std::greater<uint64_t>());
            int best = -INF;
            Move best_move(Move::NO_MOVE);
            for (int index = 0; index < moves.size(); ++index)
            {
                if (defer_sort && index == 1)
                    std::sort(ranked.begin() + 1, end, std::greater<uint64_t>());
                const Move m{static_cast<uint16_t>(ranked[index])};
                bool quiet = !board.isCapture(m) && m.typeOf() != Move::PROMOTION;
                const bool late_quiet = quiet && !checked && m != killers[ply][0] && m != killers[ply][1];
                const auto previous = push(m);
                const bool gives_check = board.inCheck();
                if (prune && late_quiet && !gives_check && best > -MATE_THRESHOLD && depth <= 3 &&
                    index >= 3 + depth * depth && (depth <= 2 || evaluation + 110 * depth <= alpha))
                {
                    pop(m, previous);
                    continue;
                }
                int score;
                try
                {
                    if (index == 0)
                        score = -negamax(depth - 1, -beta, -alpha, ply + 1);
                    else
                    {
                        int reduction = 0;
                        if (selective && depth >= 3 && index >= 3 && late_quiet && !gives_check && ply > 0)
                        {
                            reduction = 1 + (index >= 6 && depth >= 4) + (index >= 12 && depth >= 6)
                                        + (index >= 20 && depth >= 8) - !scout;
                        }
                        score = -negamax(depth - 1 - reduction, -alpha - 1, -alpha, ply + 1);
                        if (reduction && score > alpha)
                            score = -negamax(depth - 1, -alpha - 1, -alpha, ply + 1);
                        if (alpha < score && score < beta)
                            score = -negamax(depth - 1, -beta, -alpha, ply + 1);
                    }
                }
                catch (...)
                {
                    pop(m, previous);
                    throw;
                }
                pop(m, previous);
                if (score > best)
                {
                    best = score;
                    best_move = m;
                }
                if (score > alpha)
                {
                    alpha = score;
                    set_pv(ply, m);
                }
                if (alpha >= beta)
                {
                    if (quiet)
                    {
                        if (killers[ply][0] != m)
                        {
                            killers[ply][1] = killers[ply][0];
                            killers[ply][0] = m;
                        }
                        const int bonus = std::min(1500, 24 * depth * depth);
                        update_history(m, bonus);
                        for (int earlier = 0; earlier < index; ++earlier)
                        {
                            const Move failed{static_cast<uint16_t>(ranked[earlier])};
                            if (failed.typeOf() != Move::PROMOTION && !board.isCapture(failed))
                                update_history(failed, -bonus / 2);
                        }
                    }
                    break;
                }
            }
            int bound = best <= original_alpha ? UPPER : best >= beta ? LOWER
                                                                      : EXACT;
            if (!restricted_root && bound != UPPER)
                hint = {board.hash(), best_move};
            if (!restricted_root && depth >= entry.depth)
                tt->write(hash, pack(best, ply), depth, bound, best_move);
            return best;
        }
        void extend_line(Result &result)
        {
            if (result.line.empty() || result.line.size() >= size_t(result.depth))
                return;
            std::vector<uint64_t> previous;
            previous.reserve(result.depth);
            for (Move move : result.line)
            {
                if (!board.isLegal(move))
                    break;
                previous.push_back(push(move));
            }
            if (previous.size() == result.line.size())
                while (result.line.size() < size_t(result.depth) && !draw())
                {
                    const auto entry = tt->read(key());
                    if (entry.bound != EXACT || entry.depth < result.depth - int(result.line.size()) || !board.isLegal(entry.move))
                        break;
                    result.line.push_back(entry.move);
                    previous.push_back(push(entry.move));
                }
            while (!previous.empty())
            {
                pop(result.line[previous.size() - 1], previous.back());
                previous.pop_back();
            }
        }
        std::string record(const Result &result) const
        {
            std::ostringstream out;
            out.precision(12);
            out << result.score << ' ' << result.depth << ' ' << result.nodes << ' '
                << elapsed() << ' ' << result.stopped;
            for (Move m : result.line)
                out << ' ' << uci::moveToUci(m);
            return out.str();
        }
        Result search(const char *fen, const char *moves, const char *restricted, const char *hints,
                      double seconds, double target, int depth_limit, uint64_t node_limit,
                      StopCallback stop_callback, InfoCallback info_callback, bool use_lmr,
                      Clock::time_point start, int workers, int helper = 0)
        {
            started = start;
            hard = seconds;
            soft = target;
            max_nodes = node_limit;
            nodes = 0;
            stop = stop_callback;
            info = info_callback;
            selective = use_lmr;
            board = load_board(fen);
            signature = mix(board.hash());
            std::istringstream replay(moves ? moves : "");
            std::string word;
            while (replay >> word)
            {
                Move m = uci::uciToMove(board, word);
                if (!board.isLegal(m))
                    throw std::invalid_argument("Illegal game history");
                push(m);
            }
            roots = legal();
            if (roots.empty())
                return {board.inCheck() ? -MATE : 0, 0, 0, false, {}};
            if (insufficient(board) || board.halfMoveClock() >= 150 || board.isRepetition(4))
                return {};
            if (restricted && *restricted)
            {
                roots = parse_moves(board, restricted);
                if (roots.empty())
                    throw std::invalid_argument("No legal root moves were supplied");
            }
            book.clear();
            std::istringstream hint_input(hints ? hints : "");
            while (hint_input >> word)
            {
                auto separator = word.find(':');
                if (separator == std::string::npos)
                    throw std::invalid_argument("Invalid opening hint");
                Move m = uci::uciToMove(board, word.substr(0, separator));
                double weight = std::stod(word.substr(separator + 1));
                if (!board.isLegal(m) || !std::isfinite(weight))
                    throw std::invalid_argument("Invalid opening hint");
                book[m.move()] = int(std::max(-1000000.0, std::min(100000.0, weight * 1000)));
            }
            std::memset(history, 0, sizeof(history));
            for (auto &pair : killers)
                pair = {Move(Move::NO_MOVE), Move(Move::NO_MOVE)};
            for (auto &line : pv)
                line.clear();
            root_preference = Move(Move::NO_MOVE);
            ordered(roots, root_preference, 0);
            if (helper)
                root_preference = roots[(helper * 3 + helper / 3) % roots.size()];
            Result best{static_score(), 0, 0, false, {roots.front()}};
            int stable = 0;
            const int ceiling = depth_limit == 0 ? MAX_PLY - 1 : depth_limit;
            const bool parallel = workers > 1 && ceiling >= 6 && !node_limit && roots.size() > 1 && (seconds == 0 || seconds >= 0.05);
            Helpers team(parallel ? workers - 1 : 0);
            for (int depth = helper ? 2 + helper % 2 : 1; depth <= ceiling; ++depth)
            {
                try
                {
                    check(true);
                    if (helper && depth >= 5 && depth < ceiling && (depth + helper) % (2 + helper % 3) == 0)
                        continue;
                    if (depth == 3 && parallel)
                    {
                        for (int i = 0; i < workers - 1; ++i)
                        {
                            try
                            {
                                team.threads.emplace_back([&, i, cache = tt]
                                                          {
                                                              try
                                                              {
                                                                  Engine assistant(*cache, weights);
                                                                  assistant.done = &team.done;
                                                                  team.results[i] = assistant.search(fen, moves, restricted, hints, seconds,
                                                                                                     0, depth_limit, 0, nullptr, nullptr, use_lmr, start, 1, i + 1);
                                                              }
                                                              catch (...)
                                                              {
                                                              }
                                                          });
                            }
                            catch (const std::system_error &)
                            {
                                break;
                            }
                        }
                    }
                    const bool aspiration = depth >= 4 && best.depth == depth - 1;
                    int alpha = aspiration ? std::max(-INF, best.score - 40) : -INF;
                    int beta = aspiration ? std::min(INF, best.score + 40) : INF;
                    int score = negamax(depth, alpha, beta, 0);
                    if (score <= alpha || score >= beta)
                        score = negamax(depth, -INF, INF, 0);
                    if (pv[0].empty())
                        throw std::runtime_error("Missing principal variation");
                    stable = pv[0][0] == best.line[0] && std::abs(score - best.score) <= 20 ? stable + 1 : 0;
                    best.score = score;
                    best.line = pv[0];
                    best.depth = depth;
                    best.nodes = nodes;
                    root_preference = best.line.front();
                    if (info)
                    {
                        auto text = record(best);
                        info(text.c_str());
                    }
                    if (std::abs(score) >= MATE_THRESHOLD && MATE - std::abs(score) <= depth)
                        break;
                    if (soft > 0 && elapsed() >= soft && stable >= 3 && depth >= 4)
                        break;
                }
                catch (const Stopped &)
                {
                    best.stopped = true;
                    break;
                }
            }
            team.join();
            best.nodes = nodes;
            for (auto &candidate : team.results)
            {
                best.nodes += candidate.nodes;
                const bool protects_mate = best.score >= MATE_THRESHOLD && MATE - best.score <= best.depth;
                if ((!protects_mate && candidate.depth > best.depth) || (candidate.score >= MATE_THRESHOLD && MATE - candidate.score <= candidate.depth && candidate.score > best.score))
                {
                    best.score = candidate.score;
                    best.depth = candidate.depth;
                    best.line = std::move(candidate.line);
                }
            }
            extend_line(best);
            return best;
        }
    };

    void output(const std::string &text, char *dest, size_t size)
    {
        if (!dest || size <= text.size())
            throw std::invalid_argument("Output buffer too small");
        std::memcpy(dest, text.c_str(), text.size() + 1);
    }
    uint64_t perft(Board &board, int depth)
    {
        if (depth == 0)
            return 1;
        Movelist moves;
        movegen::legalmoves(moves, board);
        if (depth == 1)
            return moves.size();
        uint64_t nodes = 0;
        for (auto m : moves)
        {
            board.makeMove(m);
            nodes += perft(board, depth - 1);
            board.unmakeMove(m);
        }
        return nodes;
    }
}

SC_API int sc_install_network(const unsigned char *data, size_t length)
{
    if (!data || length != sizeof(jellyfish::neural::Network))
        return 0;
    try
    {
        std::call_once(jellyfish::neural::initialized, [=] {
            std::memcpy(&jellyfish::neural::network, data, length);
            jellyfish::neural::enabled.store(true, std::memory_order_release);
        });
        return 1;
    }
    catch (...) { return 0; }
}
SC_API int sc_abi_version() { return 1; }
SC_API void *sc_create(int mb)
{
    try
    {
        return new jellyfish::Engine(mb);
    }
    catch (...)
    {
        return nullptr;
    }
}
SC_API void sc_destroy(void *engine) { delete static_cast<jellyfish::Engine *>(engine); }
SC_API int sc_resize(void *engine, int mb)
{
    try
    {
        static_cast<jellyfish::Engine *>(engine)->resize(mb);
        return 0;
    }
    catch (...)
    {
        return -1;
    }
}
SC_API void sc_clear(void *engine)
{
    auto &core = *static_cast<jellyfish::Engine *>(engine);
    core.tt->clear();
    std::fill(core.ordering.begin(), core.ordering.end(), jellyfish::Engine::OrderingEntry{});
}
SC_API int sc_search_parallel(void *engine, const char *fen, const char *moves, const char *roots,
                              const char *hints, double seconds, double soft, int depth, uint64_t nodes,
                              jellyfish::StopCallback stop, jellyfish::InfoCallback info, int selective,
                              int threads, char *dest, size_t size)
{
    try
    {
        if (!engine || depth < 0 || depth >= jellyfish::MAX_PLY || !std::isfinite(seconds) || !std::isfinite(soft) || seconds < 0 || soft < 0 || soft > seconds || threads < 1 || threads > jellyfish::MAX_THREADS)
            throw std::invalid_argument("Invalid native search limits");
        auto &core = *static_cast<jellyfish::Engine *>(engine);
        auto result = core.search(fen, moves, roots, hints, seconds, soft, depth, nodes, stop, info,
                                  selective != 0, jellyfish::Clock::now(), threads);
        jellyfish::output(core.record(result), dest, size);
        return 0;
    }
    catch (const std::exception &e)
    {
        if (dest && size)
        {
            std::strncpy(dest, e.what(), size - 1);
            dest[size - 1] = 0;
        }
        return -1;
    }
    catch (...)
    {
        return -2;
    }
}
SC_API int sc_search(void *engine, const char *fen, const char *moves, const char *roots, const char *hints,
                     double seconds, double soft, int depth, uint64_t nodes,
                     jellyfish::StopCallback stop, jellyfish::InfoCallback info, int selective,
                     char *dest, size_t size)
{
    return sc_search_parallel(engine, fen, moves, roots, hints, seconds, soft, depth, nodes,
                              stop, info, selective, 1, dest, size);
}
SC_API int64_t sc_perft(const char *fen, int depth)
{
    try
    {
        if (depth < 0 || depth > 8)
            return -1;
        auto board = jellyfish::load_board(fen);
        return int64_t(jellyfish::perft(board, depth));
    }
    catch (...)
    {
        return -1;
    }
}
SC_API int sc_evaluate(const char *fen)
{
    try
    {
        const auto board = jellyfish::load_board(fen);
        return jellyfish::position_score(board, jellyfish::evaluate_terms(board), {});
    }
    catch (...)
    {
        return 1000000;
    }
}
SC_API void *sc_create_weighted(int mb, const int *weights, size_t size)
{
    try { return new jellyfish::Engine(mb, jellyfish::read_weights(weights, size)); }
    catch (...) { return nullptr; }
}
SC_API int sc_evaluate_weighted(const char *fen, const int *weights, size_t size)
{
    try
    {
        const auto board = jellyfish::load_board(fen);
        return jellyfish::position_score(board, jellyfish::evaluate_terms(board), jellyfish::read_weights(weights, size));
    }
    catch (...) { return 1000000; }
}
SC_API int sc_eval_features(const char *fen, int *features, size_t size)
{
    try
    {
        if (!features || size != jellyfish::WEIGHT_COUNT)
            return 1000000;
        const auto board = jellyfish::load_board(fen);
        const auto eval = jellyfish::evaluate_terms(board);
        for (size_t i = 0; i < size; ++i)
            features[i] = eval.sign * eval.feature(i);
        return jellyfish::position_score(board, eval, {});
    }
    catch (...) { return 1000000; }
}
SC_API int sc_legal(const char *fen, char *dest, size_t size)
{
    try
    {
        auto board = jellyfish::load_board(fen);
        chess::Movelist moves;
        chess::movegen::legalmoves(moves, board);
        std::string text;
        for (auto m : moves)
        {
            if (!text.empty())
                text += ' ';
            text += chess::uci::moveToUci(m);
        }
        jellyfish::output(text, dest, size);
        return 0;
    }
    catch (...)
    {
        return -1;
    }
}
