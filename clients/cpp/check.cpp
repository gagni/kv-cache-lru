// Checks the C++ client against a running daemon: check SOCKET. Built and run by tests/integration/daemon.rs.
#include "kv_cache_lru.hpp"

#include <cstdio>
#include <numeric>

#define CHECK(what)                                                     \
    if (!(what)) {                                                      \
        std::fprintf(stderr, "check.cpp:%d: %s\n", __LINE__, #what);    \
        return 1;                                                       \
    }

int main(int argc, char** argv) {
    CHECK(argc == 2);
    kv_cache_lru::Client client(argv[1], "cpp/check");
    kv_cache_lru::Found found;
    kv_cache_lru::Content content;

    std::vector<int> tokens(3000);
    std::iota(tokens.begin(), tokens.end(), 1);
    CHECK(!client.find(tokens, 0, 2999, 100, -1, found));

    kv_cache_lru::State state;
    state.tokens.assign(tokens.begin(), tokens.begin() + 2000);
    state.points = {500, 1999};
    state.turn = 1999;
    state.owner = "someone";
    state.keep_s = 60;
    state.read_s = 20;
    state.content.resize(20u << 20);
    for (size_t i = 0; i < state.content.size(); ++i) state.content[i] = (uint8_t) (i * 31 >> 8);
    const std::vector<uint8_t> expected = state.content;
    client.keep(std::move(state));

    CHECK(client.find(tokens, 0, 2999, 100, -1, found));
    CHECK(found.at == 2000 && found.bytes == expected.size() && found.level == "ram");
    CHECK(client.open(found, 1000, content) == kv_cache_lru::Fetch::ready);
    CHECK(content.size() == expected.size() && std::memcmp(content.data(), expected.data(), expected.size()) == 0);

    CHECK(client.find(tokens, 0, 1999, 100, -1, found) && found.at == 1999 && found.tokens == 2000);
    CHECK(client.find(tokens, 0, 1998, 100, -1, found) && found.at == 500);
    CHECK(!client.find(tokens, 500, 1998, 100, -1, found));
    found.id = "00000000000000ff";
    CHECK(client.open(found, 0, content) == kv_cache_lru::Fetch::gone);

    // without a daemon, nothing is found and nothing waits
    kv_cache_lru::Client alone("/nonexistent/kv.sock", "cpp/check");
    kv_cache_lru::State lost;
    lost.tokens = {1, 2, 3};
    lost.content.resize(10);
    alone.keep(std::move(lost));
    CHECK(!alone.find(tokens, 0, 2999, 100, -1, found) && alone.flush(1000));
    std::puts("ok");
    return 0;
}
