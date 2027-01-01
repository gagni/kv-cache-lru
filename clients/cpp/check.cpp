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

    // a content written straight into the daemon's memory; one that could not be written is not kept, and holds nothing up
    kv_cache_lru::State longer;
    longer.tokens.assign(tokens.begin(), tokens.begin() + 2500);
    longer.owner = "someone";
    longer.read_s = 25;
    const auto write = [&](uint8_t* to) { return std::memcpy(to, expected.data(), expected.size()) != nullptr; };
    CHECK(!client.keep(longer, expected.size(), [](uint8_t*) { return false; }));
    CHECK(client.find(tokens, 0, 2999, 100, -1, found) && found.at == 2000);
    CHECK(client.keep(longer, expected.size(), write));
    CHECK(client.find(tokens, 0, 2999, 100, -1, found) && found.at == 2500 && found.bytes == expected.size());
    CHECK(client.open(found, 1000, content) == kv_cache_lru::Fetch::ready);
    CHECK(content.size() == expected.size() && std::memcmp(content.data(), expected.data(), expected.size()) == 0);
    CHECK(client.answers());

    // the daemon restarts here (tests/integration/daemon.rs): the next call finds it again at once
    std::puts("kept");
    std::fflush(stdout);
    CHECK(std::getchar() == '\n');
    CHECK(client.find(tokens, 0, 2999, 100, -1, found) && found.at == 2500 && found.level == "disk");

    // a daemon that does not answer makes one call wait, not the next ones
    const std::string silent = std::string(argv[1]) + ".silent";
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    std::snprintf(address.sun_path, sizeof address.sun_path, "%s", silent.c_str());
    const int listener = ::socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(bind(listener, (const sockaddr*) &address, sizeof address) == 0 && listen(listener, 8) == 0);
    kv_cache_lru::Client ignored(silent, "cpp/check");
    CHECK(!ignored.find(tokens, 0, 2999, 100, -1, found));
    const auto since = std::chrono::steady_clock::now();
    CHECK(!ignored.find(tokens, 0, 2999, 100, -1, found));
    CHECK(std::chrono::steady_clock::now() - since < std::chrono::seconds(1));

    // without a daemon, nothing is found and nothing waits
    kv_cache_lru::Client alone("/nonexistent/kv.sock", "cpp/check");
    kv_cache_lru::State lost;
    lost.tokens = {1, 2, 3};
    lost.content.resize(10);
    CHECK(!alone.answers() && !alone.keep(longer, expected.size(), write));
    alone.keep(std::move(lost));
    CHECK(!alone.find(tokens, 0, 2999, 100, -1, found) && alone.flush(1000));
    std::puts("ok");
    return 0;
}
