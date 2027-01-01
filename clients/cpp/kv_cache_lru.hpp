// Client of kv-cache-lru for engines in C++17: one header, no dependency. See README.md.
//
// A call finds nothing when the daemon is absent, slow or refuses: an engine never fails because of it.
#pragma once

#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <map>
#include <mutex>
#include <string>
#include <thread>
#include <utility>
#include <vector>

namespace kv_cache_lru {

static_assert(sizeof(int) == 4, "tokens go as 32-bit integers");

// A stored state that holds the start of a prompt.
struct Found {
    std::string id;
    int64_t at = 0;       // how many of the prompt's tokens it gives
    int64_t tokens = 0;   // how many the whole state holds: `at`, or more
    uint64_t bytes = 0;
    std::string level;    // where it comes from: ram, disk or s3
    double wait_s = 0;    // expected seconds until it is in RAM
};

// A state to keep.
struct State {
    std::vector<int> tokens;        // what it stands for
    std::vector<int64_t> points;    // where the engine can start again from, besides the end
    int64_t turn = -1;              // the point that tells which conversation it is (-1: the end): a later state with the
                                    // same tokens up to there replaces this one
    bool shared = false;            // a start many conversations have in common
    std::string owner;              // the user; the daemon keeps a digest of it
    double keep_s = -1;             // guaranteed for these seconds after its last use (-1: the daemon's setting)
    double read_s = 0;              // what reading the tokens again costs
    std::vector<uint8_t> content;
};

enum class Fetch { ready, coming, gone };

// A content mapped read-only. It stays readable when the daemon deletes it.
class Content {
 public:
    Content() = default;
    Content(int fd, size_t bytes) : size_(bytes) {
        void* at = mmap(nullptr, bytes, PROT_READ, MAP_SHARED | MAP_POPULATE, fd, 0);
        data_ = at == MAP_FAILED ? nullptr : (const uint8_t*) at;
    }
    Content(Content&& other) noexcept { *this = std::move(other); }
    Content& operator=(Content&& other) noexcept {
        std::swap(data_, other.data_);
        std::swap(size_, other.size_);
        return *this;
    }
    ~Content() {
        if (data_ != nullptr) munmap((void*) data_, size_);
    }
    const uint8_t* data() const { return data_; }
    size_t size() const { return data_ == nullptr ? 0 : size_; }

 private:
    const uint8_t* data_ = nullptr;
    size_t size_ = 0;
};

namespace detail {

using Fields = std::map<std::string, std::string>;
using Clock = std::chrono::steady_clock;

inline std::string line(const char* name, const std::string& value) { return std::string(name) + "=" + value + "\n"; }

inline std::string line(const char* name, double value) {
    char text[32];
    std::snprintf(text, sizeof text, "%.9g", value);
    return line(name, std::string(text));
}

// One connection to the daemon, opened when it is needed, and again when the daemon has restarted. Only a daemon that is there
// and does not answer in time is left alone for a while: with no daemon at all, asking again costs nothing.
class Connection {
 public:
    explicit Connection(std::string socket) : socket_(std::move(socket)) {}
    ~Connection() { drop(); }
    Connection(const Connection&) = delete;
    Connection& operator=(const Connection&) = delete;

    // What was reserved on this connection and not committed is given back with it.
    void drop() {
        if (fd_ >= 0) close(fd_);
        fd_ = -1;
    }

    // Sends a request and waits for its answer, `wait_ms` at most; `file` gets the descriptor that comes with it.
    bool call(const std::string& header, const void* body, size_t bytes, int wait_ms, Fields& answer, int* file = nullptr) {
        if (Clock::now() < retry_ || !connect_(wait_ms)) return false;
        uint32_t lengths[2] = {(uint32_t) header.size(), (uint32_t) bytes};
        std::string start((const char*) lengths, sizeof lengths);
        start += header;
        errno = 0;
        if (send_(start.data(), start.size()) && send_(body, bytes) && receive(answer, file)) return answer.count("refused") == 0;
        return give_up();
    }

 private:
    bool connect_(int wait_ms) {
        if (fd_ >= 0 && broken()) drop();
        if (fd_ >= 0) return timeout(wait_ms);
        sockaddr_un address{};
        if (socket_.size() >= sizeof address.sun_path) return false;
        address.sun_family = AF_UNIX;
        std::memcpy(address.sun_path, socket_.c_str(), socket_.size() + 1);
        fd_ = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (fd_ >= 0 && timeout(wait_ms) && connect(fd_, (const sockaddr*) &address, sizeof address) == 0) return true;
        return give_up();
    }
    // Between two calls the daemon sends nothing: anything to read then is the end of the connection.
    bool broken() const {
        char byte;
        return recv(fd_, &byte, 1, MSG_PEEK | MSG_DONTWAIT) >= 0 || (errno != EAGAIN && errno != EINTR);
    }
    bool give_up() {
        if (errno == EAGAIN) retry_ = Clock::now() + std::chrono::seconds(5);   // (the time to answer ran out)
        drop();
        return false;
    }
    bool timeout(int wait_ms) {
        const timeval wait{wait_ms / 1000, (wait_ms % 1000) * 1000};
        return setsockopt(fd_, SOL_SOCKET, SO_RCVTIMEO, &wait, sizeof wait) == 0 &&
               setsockopt(fd_, SOL_SOCKET, SO_SNDTIMEO, &wait, sizeof wait) == 0;
    }
    bool send_(const void* data, size_t bytes) {
        for (size_t sent = 0; sent < bytes;) {
            const ssize_t n = send(fd_, (const char*) data + sent, bytes - sent, MSG_NOSIGNAL);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) return false;
            sent += (size_t) n;
        }
        return true;
    }
    // The descriptor comes with the first bytes.
    bool receive_(void* data, size_t bytes, int* file) {
        for (size_t got = 0; got < bytes;) {
            alignas(cmsghdr) char space[CMSG_SPACE(sizeof(int))];
            iovec part{(char*) data + got, bytes - got};
            msghdr message{};
            message.msg_iov = &part;
            message.msg_iovlen = 1;
            message.msg_control = space;
            message.msg_controllen = sizeof space;
            const ssize_t n = recvmsg(fd_, &message, MSG_CMSG_CLOEXEC);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) return false;
            const cmsghdr* control = CMSG_FIRSTHDR(&message);
            if (control != nullptr && control->cmsg_type == SCM_RIGHTS) {
                int fd = -1;
                std::memcpy(&fd, CMSG_DATA(control), sizeof fd);
                if (file != nullptr && *file < 0) *file = fd;
                else close(fd);
            }
            got += (size_t) n;
        }
        return true;
    }
    bool receive(Fields& answer, int* file) {
        uint32_t lengths[2];
        if (!receive_(lengths, sizeof lengths, file)) return false;
        std::string text((size_t) lengths[0] + lengths[1], '\0');
        if (!receive_(&text[0], text.size(), file)) return false;
        text.resize(lengths[0]);
        answer.clear();
        for (size_t at = 0, end; (end = text.find('\n', at)) != std::string::npos; at = end + 1) {
            const size_t equal = text.find('=', at);
            if (equal < end) answer[text.substr(at, equal - at)] = text.substr(equal + 1, end - equal - 1);
        }
        return true;
    }

    std::string socket_;
    int fd_ = -1;
    Clock::time_point retry_{};
};

// The memory of a content to come, mapped to be written; takes the descriptor.
class Writable {
 public:
    Writable(int fd, size_t bytes) : size_(bytes), data_(mmap(nullptr, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)) { close(fd); }
    ~Writable() {
        if (data_ != MAP_FAILED) munmap(data_, size_);
    }
    Writable(const Writable&) = delete;
    Writable& operator=(const Writable&) = delete;
    uint8_t* data() const { return data_ == MAP_FAILED ? nullptr : (uint8_t*) data_; }

 private:
    size_t size_;
    void* data_;
};

}  // namespace detail

class Client {
 public:
    // `space` names who can read the contents: the model, the build and the settings of the engine.
    Client(const std::string& socket, std::string space)
        : socket_(socket), space_(std::move(space)), asks_(socket), sends_(socket), sender_([this] { run(); }) {}
    ~Client() {
        {
            std::lock_guard<std::mutex> hold(lock_);
            stop_ = true;
        }
        changed_.notify_all();
        sender_.join();
    }

    // Whether a daemon answers, to tell who starts the engine: nothing below needs one.
    bool answers() const {
        detail::Fields answer;
        return detail::Connection(socket_).call(detail::line("op", "stats"), nullptr, 0, 1000, answer);
    }

    // The stored state that saves the most time for these tokens, past the `floor` the engine has already and up to
    // `limit`. One that is not in RAM starts to come: `open` gives it once it is there.
    bool find(const std::vector<int>& tokens, int64_t floor, int64_t limit, double tokens_per_s, double keep_s, Found& out) {
        {   // a state that was just set aside may be the one
            std::unique_lock<std::mutex> hold(lock_);
            changed_.wait_for(hold, std::chrono::milliseconds(500), [&] { return !sending(tokens, floor); });
        }
        using detail::line;
        std::string header = line("op", "find") + line("space", space_) + line("floor", std::to_string(floor)) +
                             line("limit", std::to_string(limit)) + line("tokens_per_second", tokens_per_s);
        if (keep_s >= 0) header += line("keep", keep_s);
        detail::Fields answer;
        if (!asks_.call(header, tokens.data(), tokens.size() * sizeof(int), 2000, answer) || answer["id"].empty()) return false;
        out.id = answer["id"];
        out.at = std::atoll(answer["at"].c_str());
        out.tokens = std::atoll(answer["tokens"].c_str());
        out.bytes = std::strtoull(answer["bytes"].c_str(), nullptr, 10);
        out.level = answer["level"];
        out.wait_s = std::atof(answer["wait"].c_str());
        return true;
    }

    // Any thread can wait here: each call has a connection of its own.
    Fetch open(const Found& found, int wait_ms, Content& out) const {
        using detail::line;
        const std::string header = line("op", "open") + line("id", found.id) + line("wait_ms", std::to_string(wait_ms));
        detail::Fields answer;
        int fd = -1;
        const bool answered = detail::Connection(socket_).call(header, nullptr, 0, wait_ms + 2000, answer, &fd);
        if (fd >= 0) {
            out = Content(fd, std::strtoull(answer["bytes"].c_str(), nullptr, 10));
            close(fd);
            return out.data() != nullptr ? Fetch::ready : Fetch::gone;
        }
        return answered && answer["state"] == "coming" ? Fetch::coming : Fetch::gone;
    }

    // Returns at once: a thread sends the state.
    void keep(State&& state) {
        {
            std::lock_guard<std::mutex> hold(lock_);
            states_.push_back(std::move(state));
        }
        changed_.notify_all();
    }

    // The same without a copy of the content in this process: `write` gets a `uint8_t*` to the `bytes` bytes that the daemon
    // will read, fills them and says whether it could (`state.content` is not used). Waits for the daemon's answer: false when
    // the state is not kept. Any thread can call it.
    template <class Write>
    bool keep(const State& state, size_t bytes, Write&& write) {
        using detail::line;
        std::lock_guard<std::mutex> hold(sending_);
        const int wait_ms = 5000 + (int) (bytes >> 20);   // (the daemon reads the whole content before it answers)
        detail::Fields answer;
        int fd = -1;
        const std::string reserve = line("op", "reserve") + line("tokens", std::to_string(state.tokens.size())) +
                                    line("bytes", std::to_string(bytes));
        if (!sends_.call(reserve, nullptr, 0, wait_ms, answer, &fd) || fd < 0) return false;
        struct Undo {   // what is reserved and not written is given back with the connection
            detail::Connection* daemon;
            ~Undo() {
                if (daemon != nullptr) daemon->drop();
            }
        } undo{&sends_};
        if (!fill(fd, bytes, write)) return false;
        undo.daemon = nullptr;

        std::string points;
        for (int64_t point : state.points) points += (points.empty() ? "" : ",") + std::to_string(point);
        std::string commit = line("op", "commit") + line("ticket", answer["ticket"]) + line("space", space_) +
                             line("owner", state.owner) + line("shared", state.shared ? "1" : "0") + line("points", points) +
                             line("read_seconds", state.read_s);
        if (state.turn >= 0) commit += line("turn", std::to_string(state.turn));
        if (state.keep_s >= 0) commit += line("keep", state.keep_s);
        return sends_.call(commit, state.tokens.data(), state.tokens.size() * sizeof(int), wait_ms, answer);
    }

    // Waits until every state was sent, `wait_ms` at most.
    bool flush(int wait_ms) {
        std::unique_lock<std::mutex> hold(lock_);
        return changed_.wait_for(hold, std::chrono::milliseconds(wait_ms), [this] { return states_.empty(); });
    }

 private:
    // Whether a state on its way shares more than `floor` tokens with these.
    bool sending(const std::vector<int>& tokens, int64_t floor) const {
        for (const State& state : states_) {
            const size_t most = std::min(tokens.size(), state.tokens.size());
            const auto differ = std::mismatch(tokens.begin(), tokens.begin() + (std::ptrdiff_t) most, state.tokens.begin());
            if (differ.first - tokens.begin() > floor) return true;
        }
        return false;
    }

    void run() {
        std::unique_lock<std::mutex> hold(lock_);
        for (;;) {
            changed_.wait(hold, [this] { return stop_ || !states_.empty(); });
            if (states_.empty()) return;
            State& state = states_.front();   // (kept in the queue until it is sent: `flush` waits for it)
            hold.unlock();
            keep(state, state.content.size(), [&](uint8_t* to) {
                std::memcpy(to, state.content.data(), state.content.size());
                return true;
            });
            hold.lock();
            states_.pop_front();
            changed_.notify_all();
        }
    }

    // Nothing is mapped any more when this returns: from the commit on, a content does not change.
    template <class Write>
    static bool fill(int fd, size_t bytes, Write&& write) {
        const detail::Writable memory(fd, bytes);
        return memory.data() != nullptr && write(memory.data());
    }

    std::string socket_, space_;
    detail::Connection asks_, sends_;
    std::mutex sending_;   // who uses `sends_`
    std::mutex lock_;
    std::condition_variable changed_;
    std::deque<State> states_;
    bool stop_ = false;
    std::thread sender_;   // (last: it uses all the others)
};

}  // namespace kv_cache_lru
