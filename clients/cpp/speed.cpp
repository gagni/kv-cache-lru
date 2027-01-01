// Times what an engine waits for with a running daemon: speed write SOCKET, then speed read SOCKET (after a restart of
// the daemon to read from the disk). The contents have the size of DeepSeek V4.1 Flash's states in Strata.
#include "kv_cache_lru.hpp"

#include <cstdio>
#include <random>

using Clock = std::chrono::steady_clock;

static double ms_since(Clock::time_point start) {
    return std::chrono::duration<double, std::milli>(Clock::now() - start).count();
}

int main(int argc, char** argv) {
    if (argc != 3) return 2;
    const bool write = std::string(argv[1]) == "write";
    kv_cache_lru::Client client(argv[2], "cpp/speed");
    for (const int length : {8'000, 30'000, 250'000}) {
        std::mt19937 random((unsigned) length);
        std::vector<int> tokens((size_t) length + 100);
        for (int& token : tokens) token = (int) (random() % 128'000);
        if (write) {
            kv_cache_lru::State state;
            state.tokens.assign(tokens.begin(), tokens.begin() + length);
            state.points = {length - 8192 > 0 ? length - 8192 : 1, length - 1024, length - 1};
            state.turn = length - 1;
            state.read_s = length / 3000.0;
            state.content.resize((size_t) length * 1200 + (20u << 20));
            for (size_t i = 0; i + 4 <= state.content.size(); i += 4) *(uint32_t*) &state.content[i] = (uint32_t) random();
            const double megabytes = (double) state.content.size() / 1e6;
            const auto start = Clock::now();
            client.keep(std::move(state));
            const double returned = ms_since(start);
            client.flush(60'000);
            std::printf("%d tokens, %.0f MB: keep returns in %.2f ms, in the daemon after %.0f ms\n", length, megabytes, returned,
                        ms_since(start));
        }
        kv_cache_lru::Found found;
        kv_cache_lru::Content content;
        auto start = Clock::now();
        if (!client.find(tokens, 0, (int64_t) tokens.size() - 1, 3000, -1, found)) {
            std::printf("%d tokens: nothing found\n", length);
            continue;
        }
        const double find = ms_since(start);
        start = Clock::now();
        kv_cache_lru::Fetch state;
        while ((state = client.open(found, 1000, content)) == kv_cache_lru::Fetch::coming) {}
        const double open = ms_since(start);
        start = Clock::now();
        const std::vector<uint8_t> copy(content.data(), content.data() + content.size());
        std::printf("%d tokens: found in %s in %.2f ms, open %.1f ms (%.1f s expected), read %.0f ms\n", length,
                    found.level.c_str(), find, open, found.wait_s, ms_since(start));
        if (state != kv_cache_lru::Fetch::ready || copy.empty()) return 1;
    }
    return 0;
}
