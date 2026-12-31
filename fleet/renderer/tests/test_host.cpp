// Host-side tests: no GPU needed. Scene contract parsing, camera interpolation
// and holds, tile geometry, wire formats.
#include <fcntl.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <array>
#include <atomic>
#include <cmath>
#include <cstring>
#include <functional>
#include <mutex>
#include <thread>
#include <fstream>
#include <regex>
#include <sstream>
#include <string>
#include <vector>

#include "../src/access.h"
#include "../src/admit.h"
#include "../src/budget.h"
#include "../src/checker.h"
#include "../src/params.h"
#include "../src/font_sdf.h"
#include "../src/jpeg.h"
#include "../src/json.h"
#include "../src/nvenc.h"
#include "../src/ppm.h"
#include "../src/proto.h"
#include "../src/scene.h"
#include "../src/server.h"
#include "../src/subscriber.h"
#include "../src/threads.h"
#include "../src/world.h"
#include "../src/relief.h"
#include "check.h"
#include "clouds_check.h"
#include "denoise_check.h"
#include "tls_check.h"

struct ServerTest {
  // A frame source with a stream's interfaces and no GPU: it counts what the server asked of it.
  struct FakeSource : FrameSource {
    explicit FakeSource(bool public_poster, bool admission = true) : public_poster(public_poster), admission(admission) {}
    bool public_poster, admission;
    std::atomic<int> reads{0}, raws{0};
    std::mutex mu;
    std::vector<std::shared_ptr<Subscriber>> subs;  // every stream subscribed, in order
    std::shared_ptr<Subscriber> subscribe(int h, int q) override {
      auto s = std::make_shared<Subscriber>();
      s->want_h = h;
      s->want_q = q;
      std::lock_guard<std::mutex> l(mu);
      subs.push_back(s);
      return s;
    }
    void unsubscribe(const std::shared_ptr<Subscriber>& s) override { s->close(); }
    size_t subscribed() {
      std::lock_guard<std::mutex> l(mu);
      return subs.size();
    }
    void wake() override {}
    bool post_scene(const std::string&, std::string*) override { return false; }
    bool post_budget(const std::string&, std::string*) override { return false; }
    bool raw_frame(double, std::string*, std::string*) override {
      ++raws;
      return false;
    }
    bool next_frame(int, std::vector<uint8_t>* rgba, int* w, int* h, std::string*) override {
      ++reads;
      *w = *h = 16;
      rgba->assign(16 * 16 * 4, 0xff);
      return true;
    }
    bool allows_fleet_still() const override { return public_poster; }
    std::string health_json() override { return "{\"ready\":true}"; }
    // Any token shaped like one is admitted: these tests are about what follows admission.
    bool admits(const std::string& token) override { return !admit_token_viewer(token).empty(); }
    bool requires_admit() override { return admission; }
  };

  // One request on a socket pair, the server's handler run to its end on this thread.
  static std::string exchange(Server& server, const std::string& req) {
    int fd[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fd) != 0) return {};
    Conn client(fd[0], nullptr);
    {
      Conn peer(fd[1], nullptr);
      if (!client.write_all(req.data(), req.size())) return {};
      ::shutdown(fd[0], SHUT_WR);  // nothing more is sent: a read for more ends the handler
      server.handle(peer);
    }
    client.set_read_deadline_ms(2000);
    std::string response;
    char bytes[4096];
    for (long n; (n = client.read(bytes, sizeof bytes)) > 0;) response.append(bytes, n);
    return response;
  }
  static std::string request(Server& server, const std::string& method, const std::string& target = "/still?h=16",
                             const std::string& headers = "") {
    return exchange(server, method + " " + target + " HTTP/1.1\r\nHost: localhost\r\n" + headers + "\r\n");
  }
  // A client's text message: masked (with a zero mask), at most 125 bytes.
  static std::string client_text(const std::string& text) {
    std::string f;
    f.push_back((char)0x81);
    f.push_back((char)(0x80 | text.size()));
    f.append(4, '\0');
    return f + text;
  }
  static std::string upgrade(const std::string& query) {
    return "GET /frames?" + query +
           " HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
           "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
  }
  static std::string token_for(const std::string& viewer) { return "v1.4000000000." + viewer + ".mac"; }

  // A frame stream served on its own thread until the client closes its end (or the server
  // ends the stream). `done` turns true when the server's handler has returned.
  struct Stream {
    std::unique_ptr<Conn> client;
    std::thread server_side;
    std::shared_ptr<std::atomic<bool>> done = std::make_shared<std::atomic<bool>>(false);
    std::string head;  // the response's head, as far as it was read
    void end() {
      if (client) client->shutdown_both();
      if (server_side.joinable()) server_side.join();
    }
    ~Stream() { end(); }
  };
  static std::unique_ptr<Stream> stream(Server& server, const std::string& query, const std::string& first) {
    auto st = std::make_unique<Stream>();
    int fd[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fd) != 0) return st;
    st->client.reset(new Conn(fd[0], nullptr));
    std::string req = upgrade(query);
    st->client->write_all(req.data(), req.size());
    auto done = st->done;
    int peer_fd = fd[1];
    st->server_side = std::thread([&server, peer_fd, done] {
      Conn peer(peer_fd, nullptr);
      server.handle(peer);
      *done = true;
    });
    // The first message goes after the 101, as a browser sends it.
    st->client->set_read_deadline_ms(2000);
    char b;
    while (st->head.find("\r\n\r\n") == std::string::npos && st->client->read(&b, 1) == 1) st->head.push_back(b);
    if (!first.empty()) {
      std::string m = client_text(first);
      st->client->write_all(m.data(), m.size());
    }
    return st;
  }
  static bool within(int ms, const std::function<bool()>& ok) {
    for (int i = 0; i < ms / 5; i++) {
      if (ok()) return true;
      std::this_thread::sleep_for(std::chrono::milliseconds(5));
    }
    return ok();
  }
  // What the server wrote to a stream's client so far, read until `ms` pass with nothing more.
  static std::string received(Stream& st, int ms) {
    st.client->set_read_deadline_ms(ms);
    std::string out = st.head;
    char bytes[4096];
    for (long n; (n = st.client->read(bytes, sizeof bytes)) > 0;) {
      out.append(bytes, n);
      st.client->set_read_deadline_ms(ms);
    }
    return out;
  }
  static bool closed_with(const std::string& response, uint16_t code) {
    size_t at = response.find("\r\n\r\n");
    if (at == std::string::npos || response.size() < at + 6) return false;
    const unsigned char* f = (const unsigned char*)response.data() + at + 4;
    return f[0] == 0x88 && (f[2] << 8 | f[3]) == code;
  }

  // A fleet server's scene token, in a file of its own.
  struct TokenFile {
    char dir[32] = "/tmp/fleet-routes-XXXXXX";
    std::string path;
    SceneToken token;
    TokenFile() {
      if (!mkdtemp(dir)) return;
      path = std::string(dir) + "/token";
      std::ofstream(path) << "s-1\n";
      token.configure(path, false);
    }
    ~TokenFile() {
      unlink(path.c_str());
      rmdir(dir);
    }
  };

  // A spot tile's /health says that its instance has an interruption notice, from the file its
  // unit names and from nothing a client sends.
  static void health_reports_the_spot_notice() {
    TokenFile notice;  // any file
    auto health = [](Server& s, const std::string& target) {
      std::string r = request(s, "GET", target, "X-Spot-Interruption: true\r\n");
      return r.substr(r.find("\r\n\r\n") + 4);
    };
    FakeSource source(false);
    Server tile(source);
    CHECK(health(tile, "/health?spot_interruption=true") == "{\"ready\":true}", "a renderer given no notice file reports none");
    tile.set_spot_notice(notice.path + ".absent");
    CHECK(health(tile, "/health?spot_interruption=true") == "{\"ready\":true}", "a tile without a notice reports none");
    tile.set_spot_notice(notice.path);
    CHECK(health(tile, "/health") == "{\"ready\":true,\"spot_interruption\":true}", "a tile with a notice reports it");
  }

  static void still_never_reads_a_private_fleet_frame() {
    // The configured path need not hold a token yet for the listener to be a fleet listener.
    SceneToken scene;
    scene.configure("unused.json", true);
    FakeSource desktop(false);
    Server fleet_desktop(desktop);
    fleet_desktop.set_scene_token(&scene);
    for (const char* method : {"GET", "HEAD"}) {
      auto response = request(fleet_desktop, method);
      CHECK(response.find("HTTP/1.1 404 ") == 0 && response.find("image/jpeg") == std::string::npos &&
                response.size() >= 4 && response.find("\r\n\r\n") == response.size() - 4,
            "private fleet %s returns 404 without any frame bytes", method);
    }
    CHECK(desktop.reads == 0, "private fleet requests never ask for desktop pixels (reads %d)", desktop.reads.load());

    FakeSource local_source(false);
    Server local_desktop(local_source);
    auto local = request(local_desktop, "GET");
    CHECK(local.find("HTTP/1.1 200 ") == 0 && local.find("image/jpeg") != std::string::npos && local_source.reads == 1,
          "a local desktop can still return its JPEG");
  }

  // GET /still and /raw on a fleet server need the scene token (nothing a viewer runs uses them);
  // outside the fleet they need none.
  static void still_and_raw_need_the_scene_token_on_a_fleet_server() {
    TokenFile tf;
    FakeSource renderer(true);
    Server fleet(renderer);
    fleet.set_scene_token(&tf.token);
    for (const char* target : {"/still?h=2160", "/raw?t=1"}) {
      for (const char* auth : {"", "Authorization: Bearer s-2\r\n", "Authorization: s-1\r\n"}) {
        auto r = request(fleet, "GET", target, auth);
        CHECK(r.find("HTTP/1.1 401 ") == 0, "a fleet GET %s with [%s] is refused: %.40s", target, auth, r.c_str());
      }
    }
    CHECK(renderer.reads == 0 && renderer.raws == 0, "no frame was drawn or read for a refused request (%d %d)",
          renderer.reads.load(), renderer.raws.load());
    auto still = request(fleet, "GET", "/still?h=16", "Authorization: Bearer s-1\r\n");
    CHECK(still.find("HTTP/1.1 200 ") == 0 && still.find("image/jpeg") != std::string::npos && renderer.reads == 1,
          "the scene token's holder gets the poster");
    request(fleet, "GET", "/raw?t=1", "Authorization: Bearer s-1\r\n");
    CHECK(renderer.raws == 1, "the scene token's holder reaches /raw");
    FakeSource local_source(true);
    Server local(local_source);
    request(local, "GET", "/raw?t=1");
    CHECK(local_source.raws == 1, "outside the fleet /raw needs no token");
  }

  // A fleet stream asks for no more than the page does: h up to 1080 (the request is refused
  // before the upgrade), q=hi only for an aggregator's token, and neither later by message.
  static void fleet_streams_ask_no_more_than_the_page() {
    TokenFile tf;
    FakeSource src(true);
    Server fleet(src);
    fleet.set_scene_token(&tf.token);
    for (int h : {1081, 2160}) {
      auto r = exchange(fleet, upgrade("h=" + std::to_string(h)));
      CHECK(r.find("HTTP/1.1 400 ") == 0, "a fleet stream at h=%d is refused: %.40s", h, r.c_str());
    }
    CHECK(exchange(fleet, upgrade("h=1080")).find("HTTP/1.1 101 ") == 0, "h=1080 is the page's tallest and upgrades");
    {
      auto st = stream(fleet, "h=270&q=hi", "{\"admit\":\"" + token_for("v-7") + "\"}");
      std::string got = received(*st, 1000);
      CHECK(closed_with(got, 1008) && got.find("q=hi is for aggregators") != std::string::npos && src.subscribed() == 0,
            "a viewer's q=hi is refused before it subscribes");
    }
    {
      auto st = stream(fleet, "h=270&q=hi", "{\"admit\":\"" + token_for("aggregator-1f") + "\"}");
      CHECK(within(2000, [&] { return src.subscribed() == 1; }) && src.subscribed() == 1 && src.subs[0]->want_q == kQualityHi,
            "an aggregator gets q=hi");
    }
    // A viewer's stream asks for hi or a taller picture later by message: both are ignored.
    auto st = stream(fleet, "h=270", "{\"admit\":\"" + token_for("v-8") + "\"}");
    bool served = within(2000, [&] { return src.subscribed() == 2; });
    CHECK(served, "the viewer's std stream is served");
    if (!served) return;
    std::string more = client_text("{\"h\":2160}") + client_text("{\"q\":\"hi\"}") + client_text("{\"h\":540}");
    st->client->write_all(more.data(), more.size());
    CHECK(within(2000, [&] { return src.subs[1]->want_h == 540; }) && src.subs[1]->want_q == kQualityStd,
          "h=2160 and q=hi by message are ignored (h %d q %d)", src.subs[1]->want_h.load(), src.subs[1]->want_q.load());
    // Outside the fleet the limits are the old ones.
    FakeSource local_source(true, false);
    Server local(local_source);
    auto open = stream(local, "h=2160&q=hi", "");
    CHECK(within(2000, [&] { return local_source.subscribed() == 1; }), "outside the fleet h=2160 q=hi streams");
  }

  // q=mid is a viewer's quality: asked for in the URL or later by message. The answer to an
  // unknown name lists it.
  static void fleet_streams_serve_mid() {
    TokenFile tf;
    FakeSource src(true);
    Server fleet(src);
    fleet.set_scene_token(&tf.token);
    auto bad = exchange(fleet, upgrade("h=270&q=best"));
    CHECK(bad.find("HTTP/1.1 400 ") == 0 && bad.find("q must be hi, std, mid or lo") != std::string::npos,
          "an unknown q is refused, naming the four: %s", bad.c_str());
    auto asked = stream(fleet, "h=270&q=mid", "{\"admit\":\"" + token_for("v-9") + "\"}");
    bool served = within(2000, [&] { return src.subscribed() == 1; });
    CHECK(served && src.subs[0]->want_q == kQualityMid, "a viewer's q=mid stream is served at mid");
    auto st = stream(fleet, "h=270", "{\"admit\":\"" + token_for("v-10") + "\"}");
    served = within(2000, [&] { return src.subscribed() == 2; });
    CHECK(served, "the viewer's std stream is served");
    if (!served) return;
    std::string more = client_text("{\"q\":\"mid\"}");
    st->client->write_all(more.data(), more.size());
    CHECK(within(2000, [&] { return src.subs[1]->want_q == kQualityMid; }), "q=mid by message moves a stream to mid (q %d)",
          src.subs[1]->want_q.load());
  }

  // A replaced stream whose client stopped reading ends at once: the replacement shuts its
  // socket down (StreamTable's stop), which fails the writer's blocked write, so it never waits
  // to send anything first and its place is free before the next replacement.
  static void a_replaced_stream_that_stopped_reading_ends_at_once() {
    TokenFile tf;
    FakeSource src(true);
    Server fleet(src);
    fleet.set_scene_token(&tf.token);
    fleet.streams_.set_cap(1);
    std::vector<std::unique_ptr<Stream>> held;  // every client, none of them ever read
    for (int i = 0; i < 4; i++) {
      held.push_back(stream(fleet, "h=270", "{\"admit\":\"v1.400000000" + std::to_string(i) + ".v-1.mac\"}"));
      CHECK(within(2000, [&] { return src.subscribed() == (size_t)i + 1; }), "client %d streams", i);
      if (src.subscribed() != (size_t)i + 1) return;
      // 64 MiB the client never reads: its writer blocks in a write.
      auto sub = src.subs[i];
      for (int k = 0; k < 64; k++) sub->push(std::make_shared<const std::string>(std::string(1 << 20, 'x')));
      CHECK(within(1000, [&] { return fleet.streams_.size() == 1; }) && (i == 0 || held[i - 1]->done->load()),
            "client %d replaced its predecessor's stream within 1 s (%zu open)", i, fleet.streams_.size());
      std::this_thread::sleep_for(std::chrono::milliseconds(100));
    }
  }

  // --- connections that reach no stream (access.h, fleet/PROTOCOL.md "Connection limits")

  // A server on a loopback listener, its accept loops on threads of their own. Connection
  // threads are detached and may still be ending when a test returns, so a rig is never
  // destroyed: kept from a pointer in static storage, it is not a leak to LeakSanitizer.
  struct Rig {
    char dir[32] = "/tmp/fleet-pending-XXXXXX";
    std::string token_path, tls_path;
    SceneToken token;
    FakeSource src{true};
    Server server{src};
    TlsFront tls;
    int lfd = -1, port = 0, tfd = -1, tport = 0;
    std::thread plain, secure;
    explicit Rig(bool with_tls) {
      signal(SIGPIPE, SIG_IGN);  // as open_listener does: a write to a closed connection fails
      if (!mkdtemp(dir)) return;
      token_path = std::string(dir) + "/token";
      std::ofstream(token_path) << "s-1\n";
      token.configure(token_path, false);
      server.set_scene_token(&token);
      lfd = tlscheck::listen_lo(&port);
      plain = std::thread([this] { server.accept_loop(lfd, false); });
      if (!with_tls) return;
      std::string cert, key, err;
      tlscheck::make_pair("pending", &cert, &key);
      tls_path = std::string(dir) + "/tls.json";
      tlscheck::write_secret(tls_path, cert, key);
      tls.load(tls_path, &err);
      server.tls_ = &tls;
      tfd = tlscheck::listen_lo(&tport);
      secure = std::thread([this] { server.accept_loop(tfd, true); });
    }
    // Stops accepting (the loops end on the shut listeners); open connections are the test's.
    void stop() {
      for (int fd : {lfd, tfd})
        if (fd >= 0) ::shutdown(fd, SHUT_RDWR);
      if (plain.joinable()) plain.join();
      if (secure.joinable()) secure.join();
      for (int fd : {lfd, tfd})
        if (fd >= 0) close(fd);
      unlink(token_path.c_str());
      if (!tls_path.empty()) unlink(tls_path.c_str());
      rmdir(dir);
    }
  };
  static Rig* rig(bool with_tls) {
    static std::vector<Rig*>* kept = new std::vector<Rig*>;
    kept->push_back(new Rig(with_tls));
    return kept->back();
  }
  // A TCP connection to the rig's port from `from` (a loopback address; null: any).
  static int connect_lo(int port, const char* from = nullptr) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (from) {
      sockaddr_in s{};
      s.sin_family = AF_INET;
      inet_pton(AF_INET, from, &s.sin_addr);
      bind(fd, (sockaddr*)&s, sizeof s);
    }
    sockaddr_in a{};
    a.sin_family = AF_INET;
    a.sin_port = htons((uint16_t)port);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (connect(fd, (sockaddr*)&a, sizeof a) != 0) {
      close(fd);
      return -1;
    }
    return fd;
  }
  // Whether the server closed fd (end of stream or a reset) within ms, having sent nothing first.
  static bool closed_within(int fd, int ms) {
    pollfd p{fd, POLLIN, 0};
    if (poll(&p, 1, ms) <= 0) return false;
    char b;
    return recv(fd, &b, 1, MSG_DONTWAIT) <= 0;
  }
  // A viewer's stream over the rig's plain listener: the upgrade, then its admission message.
  static std::unique_ptr<Conn> viewer(Rig& r, const std::string& id) {
    int fd = connect_lo(r.port);
    if (fd < 0) return nullptr;
    auto c = std::make_unique<Conn>(fd, nullptr);
    std::string req = upgrade("h=270");
    c->write_all(req.data(), req.size());
    c->set_read_deadline_ms(2000);
    std::string head;
    char b;
    while (head.find("\r\n\r\n") == std::string::npos && c->read(&b, 1) == 1) head.push_back(b);
    if (head.find("HTTP/1.1 101 ") != 0) return nullptr;
    std::string m = client_text("{\"admit\":\"" + token_for(id) + "\"}");
    c->write_all(m.data(), m.size());
    return c;
  }

  // Idle connections past MAX_PENDING_CONNECTIONS are closed at accept, while a viewer
  // admitted before them keeps streaming and one admitted after them still gets a stream.
  static void idle_connections_past_the_cap_are_refused_while_a_viewer_streams() {
    Rig& r = *rig(false);
    r.server.pending_.set_caps(4, MAX_PENDING_PER_SOURCE);
    auto first = viewer(r, "v-1");
    CHECK(first && within(2000, [&] { return r.src.subscribed() == 1 && r.server.pending_.size() == 0; }),
          "an admitted viewer streams and holds no pending place (%zu)", r.server.pending_.size());
    std::vector<int> idle;
    for (int i = 0; i < 4; i++) idle.push_back(connect_lo(r.port));
    CHECK(within(2000, [&] { return r.server.pending_.size() == 4; }), "4 idle connections are pending (%zu)",
          r.server.pending_.size());
    // The hook runs between a refusal's count and its close, and stalls there so a client that sees
    // the close is read at the worst moment. It pins the order: the count already includes this
    // refusal, and the descriptor is still open. Any other order of count, hook and close fails.
    static std::atomic<int> hooked, misordered;
    static const std::atomic<unsigned long long>* counter;
    hooked = 0;
    misordered = 0;
    counter = &r.server.refused_pending_;
    r.server.refuse_hook_ = [](int fd, unsigned long long counted) {
      int k = ++hooked;
      if (counted != (unsigned long long)k || counter->load() != (unsigned long long)k || fcntl(fd, F_GETFD) == -1)
        misordered++;
      usleep(100 * 1000);
    };
    int refused = 0;
    unsigned long long lagged = 0;
    for (int i = 0; i < 6; i++) {
      int fd = connect_lo(r.port);
      if (fd >= 0 && closed_within(fd, 1000)) {
        refused++;
        if (r.server.refused_pending_ < (unsigned long long)refused) lagged++;
      }
      if (fd >= 0) close(fd);
    }
    // Every close seen means every hook has returned (the close follows the hook); on a timeout
    // the checks below fail anyway.
    r.server.refuse_hook_ = nullptr;
    CHECK(lagged == 0, "a refusal is counted before its close is visible (%llu closes seen before their count)", lagged);
    CHECK(hooked == 6 && misordered == 0, "each refusal is counted, then hooked, then closed (%d hooked, %d out of order)",
          hooked.load(), misordered.load());
    CHECK(refused == 6 && r.server.refused_pending_ == 6 && r.server.pending_.size() == 4,
          "6 more past the cap are closed at once (%d closed, %llu counted, %zu pending)", refused,
          (unsigned long long)r.server.refused_pending_, r.server.pending_.size());
    for (int fd : idle) CHECK(!closed_within(fd, 0), "an idle connection inside the cap is still open");
    if (r.src.subscribed() >= 1) {
      r.src.subs[0]->push(std::make_shared<const std::string>("frame-bytes"));
      std::string got;
      char b[64];
      first->set_read_deadline_ms(2000);
      for (long n; got.find("frame-bytes") == std::string::npos && (n = first->read(b, sizeof b)) > 0;) got.append(b, n);
      CHECK(got.find("frame-bytes") != std::string::npos, "the admitted viewer still gets its frames");
    }
    for (int fd : idle) close(fd);
    CHECK(within(2000, [&] { return r.server.pending_.size() == 0; }), "the idle connections gave their places back (%zu)",
          r.server.pending_.size());
    auto second = viewer(r, "v-2");
    CHECK(second && within(2000, [&] { return r.src.subscribed() == 2; }), "a new viewer streams once places are free");
    first.reset();
    second.reset();
    CHECK(within(2000, [&] { return r.server.streams_.size() == 0; }), "both streams ended");
    r.stop();
  }

  // One source (an IPv4 address or an IPv6 /64) holds at most MAX_PENDING_PER_SOURCE places;
  // other sources still get one. The connections are socket pairs started as accepted ones from
  // these peers.
  static void one_source_cannot_take_every_pending_place() {
    Rig& r = *rig(false);
    r.server.pending_.set_caps(9, 3);
    auto peer6 = [](const char* a) {
      sockaddr_in6 s{};
      s.sin6_family = AF_INET6;
      inet_pton(AF_INET6, a, &s.sin6_addr);
      return s;
    };
    const sockaddr_in6 any_of_first = peer6("2001:db8:1:2::1");
    const std::string first_64 = pending_source((const sockaddr*)&any_of_first, sizeof any_of_first);
    std::vector<int> clients;
    auto start = [&](const sockaddr_in6& s) {
      int fd[2];
      if (socketpair(AF_UNIX, SOCK_STREAM, 0, fd) != 0) return false;
      clients.push_back(fd[0]);
      return r.server.start_connection(fd[1], (const sockaddr*)&s, sizeof s, false);
    };
    // the same /64, any interface identifier
    bool a1 = start(peer6("2001:db8:1:2::5")), a2 = start(peer6("2001:db8:1:2::6")), a3 = start(peer6("2001:db8:1:2:ffff::1"));
    bool a4 = start(peer6("2001:db8:1:2:abcd::9"));
    CHECK(a1 && a2 && a3 && !a4 && closed_within(clients[3], 1000), "a fourth connection from one /64 is refused and closed");
    bool b = start(peer6("2001:db8:1:3::5"));
    bool v4 = start(peer6("::ffff:198.51.100.7"));
    // a relay on this host (loopback) is counted only in all: four, past the per-source cap
    bool l1 = start(peer6("::1")), l2 = start(peer6("::1")), l3 = start(peer6("::1")), l4 = start(peer6("::1"));
    CHECK(b && v4 && l1 && l2 && l3 && l4, "another /64, an IPv4 source and a local relay still get places");
    CHECK(r.server.pending_.size() == 9 && r.server.pending_.from(first_64) == 3,
          "9 pending, 3 of them from the first /64 (%zu)", r.server.pending_.size());
    CHECK(!start(peer6("2001:db8:9::1")), "past the cap in all a new source is refused too");
    for (int fd : clients) close(fd);
    CHECK(within(2000, [&] { return r.server.pending_.size() == 0; }) &&
              r.server.pending_.from(first_64) == 0,
          "every place is given back when its client goes (%zu)", r.server.pending_.size());
    r.stop();
  }

  // Every way a pending connection ends gives its place back: the request deadline (one for the
  // TLS handshake and the header together), an admission message that never comes, a failed
  // or abandoned TLS handshake.
  static void pending_places_are_given_back_after_timeouts_and_failed_handshakes() {
    Rig& r = *rig(true);
    r.server.request_wait_ms_ = 600;
    r.server.admit_wait_ms_ = 300;
    auto drained = [&] { return within(3000, [&] { return r.server.pending_.size() == 0; }); };
    CHECK(r.tls.loaded(), "the rig's certificate loads");
    {
      // plain: no byte, then a header that never ends
      int idle = connect_lo(r.port), slow = connect_lo(r.port);
      CHECK(write(slow, "GET /frames?h=270 HTTP/1.1\r\n", 28) == 28, "the slow request starts");
      CHECK(within(2000, [&] { return r.server.pending_.size() == 2; }), "two plain connections pending");
      for (int i = 0; i < 8; i++) {  // a header byte every 100 ms, past the deadline
        std::this_thread::sleep_for(std::chrono::milliseconds(100));
        if (write(slow, "X", 1) != 1) break;
      }
      CHECK(closed_within(idle, 2000) && drained(), "an idle and a slow plain request end at the request deadline (%zu)",
            r.server.pending_.size());
      close(idle);
      close(slow);
    }
    {
      // an upgrade whose admission message never comes
      int fd = connect_lo(r.port);
      std::string req = upgrade("h=270");
      CHECK(write(fd, req.data(), req.size()) == (ssize_t)req.size(), "the upgrade is sent");
      CHECK(within(2000, [&] { return r.server.pending_.size() == 1; }), "an upgraded connection waits for its token");
      CHECK(drained(), "it gives its place back when the admission wait ends (%zu)", r.server.pending_.size());
      close(fd);
    }
    {
      // TLS: no ClientHello; bytes that are not TLS
      int idle = connect_lo(r.tport), junk = connect_lo(r.tport);
      CHECK(write(junk, "GET / HTTP/1.1\r\n\r\n", 18) == 18, "the plain request is sent");
      CHECK(closed_within(junk, 1000), "a connection that is not TLS is closed at once");
      CHECK(closed_within(idle, 2000) && drained(), "a handshake that never starts gives its place back (%zu)",
            r.server.pending_.size());
      close(idle);
      close(junk);
    }
    {
      // TLS: the handshake 400 ms after connecting, then no request: closed 600 ms after accept,
      // not 600 ms after the handshake
      auto t0 = std::chrono::steady_clock::now();
      int fd = connect_lo(r.tport);
      std::this_thread::sleep_for(std::chrono::milliseconds(400));
      SSL_CTX* ctx = SSL_CTX_new(TLS_client_method());
      SSL* ssl = SSL_new(ctx);
      SSL_set_fd(ssl, fd);
      bool shook = SSL_connect(ssl) == 1;
      char b;
      int got = SSL_read(ssl, &b, 1);  // ends when the server closes
      long ms = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - t0).count();
      CHECK(shook && got <= 0 && ms >= 500 && ms < 900, "one deadline covers the handshake and the header (closed after %ld ms)", ms);
      CHECK(drained(), "the handshaken connection gave its place back (%zu)", r.server.pending_.size());
      SSL_free(ssl);
      SSL_CTX_free(ctx);
      close(fd);
    }
    CHECK(r.server.refused_pending_ == 0, "nothing was refused");
    r.stop();
  }

  // One stream per viewer on a fleet server: a newer one with the same viewer's token ends the
  // older; other viewers' streams stay. At most the cap in all; a refusal is close 1013.
  static void a_fleet_server_streams_once_per_viewer_and_up_to_its_cap() {
    TokenFile tf;
    FakeSource src(true);
    Server fleet(src);
    fleet.set_scene_token(&tf.token);
    auto first = stream(fleet, "h=270", "{\"admit\":\"" + token_for("v-1") + "\"}");
    CHECK(within(2000, [&] { return src.subscribed() == 1; }), "the first stream is served");
    // The page's refreshed token names the same viewer with a later expiry.
    auto again = stream(fleet, "h=270", "{\"admit\":\"v1.4000000300.v-1.mac2\"}");
    CHECK(within(2000, [&] { return first->done->load(); }), "the viewer's newer stream ended the older one");
    CHECK(within(2000, [&] { return src.subscribed() == 2 && fleet.streams_.size() == 1; }) && !again->done->load(),
          "the newer one streams, alone (%zu open)", fleet.streams_.size());
    auto other = stream(fleet, "h=270", "{\"admit\":\"" + token_for("v-2") + "\"}");
    CHECK(within(2000, [&] { return fleet.streams_.size() == 2; }) && !again->done->load(), "another viewer streams beside it");
    fleet.streams_.set_cap(2);
    auto third = stream(fleet, "h=270", "{\"admit\":\"" + token_for("v-3") + "\"}");
    std::string got = received(*third, 1000);
    CHECK(closed_with(got, 1013) && third->done->load() && fleet.streams_.size() == 2 && src.subscribed() == 3,
          "past the cap a new viewer is refused with 1013 (%zu open)", fleet.streams_.size());
    auto replaced = stream(fleet, "h=270", "{\"admit\":\"" + token_for("v-2") + "\"}");
    CHECK(within(2000, [&] { return other->done->load() && src.subscribed() == 4; }) && !again->done->load(),
          "at the cap a viewer's newer stream still replaces its own");
    other->end();
    first->end();
    again->end();
    replaced->end();
    CHECK(within(2000, [&] { return fleet.streams_.size() == 0; }), "every ended stream gave back its place (%zu open)",
          fleet.streams_.size());
  }

  // A fleet server whose scenes brought no admission key streams to nobody, before the upgrade;
  // a server outside the fleet (a local run) streams without one.
  static void a_fleet_server_without_keys_streams_to_nobody() {
    TokenFile tf;
    FakeSource src(true, false);
    Server fleet(src);
    fleet.set_scene_token(&tf.token);
    auto r = exchange(fleet, upgrade("h=270"));
    CHECK(r.find("HTTP/1.1 503 ") == 0 && src.subscribed() == 0, "a fleet stream with no keys is refused: %.40s", r.c_str());
    FakeSource local_source(true, false);
    Server local(local_source);
    auto open = stream(local, "h=270", "");
    CHECK(within(2000, [&] { return local_source.subscribed() == 1; }), "outside the fleet a stream needs no key");
    open->end();
  }
};

static const char* kContractExample =
    R"({"epoch_unix_ms": 1761100000000, "rect": {"x":0.5,"y":0.0,"w":0.0625,"h":0.111},
        "image_aspect": 1.7778,
        "camera": [{"t": 0.0, "pos": [0,1,0], "look": [0,1,10], "fov_deg": 60.0},
                   {"t": 10.0, "pos": [5,1,0], "look": [5,1,10], "fov_deg": 60.0}],
        "time_of_day": 0.35, "words": [{"text":"HELLO","t":12.0}],
        "lights": [{"pos":[1,1,1],"color":[1,0.5,0.2],"t":30.0}]})";


// Source-level checks for pipeline.cpp, which needs CUDA and so is not built
// here. Reads the file next to this one; an unreadable file fails the check.
static std::vector<std::string> source_lines(const std::string& rel) {
  std::string me = __FILE__;
  std::string dir = me.substr(0, me.find_last_of('/') + 1);
  std::ifstream f(dir + rel);
  std::vector<std::string> out;
  for (std::string l; std::getline(f, l);) out.push_back(l);
  return out;
}
// True when the line at i runs with hmu_ held: a lock_guard on hmu_ earlier in
// the same block or an enclosing one (not inside a block already closed, like a
// try before its catch), inside the same function. Walks back character by
// character: a '{' leaves for the enclosing block, a '}' enters a closed one.
static bool under_hmu(const std::vector<std::string>& src, size_t i) {
  int depth = 0, low = 0;
  for (size_t j = i; j-- > 0;) {
    const std::string& l = src[j];
    if (l.find("lock_guard<std::mutex>") != std::string::npos && l.find("(hmu_)") != std::string::npos && depth == low)
      return true;
    for (size_t c = l.size(); c-- > 0;) {
      if (l[c] == '}') depth++;
      if (l[c] == '{') low = std::min(low, --depth);
    }
    if (!l.empty() && l[0] != ' ' && l[0] != '}' && l[0] != '/' && l[0] != '#') return false;  // a function starts here
  }
  return false;
}

static Scene two_holds() {
  Scene s;
  s.rect = {0, 0, 1, 1};
  auto K = [&](double t, double x) { s.camera.push_back(Keyframe{t, {x, 1, 0}, {x, 1, 10}, 60}); };
  K(0, 0); K(5, 0);   // hold 0..5
  K(10, 10);          // move
  K(15, 10);          // hold 10..15 (and after)
  return s;
}

// The own-GPU autopilot (fleet/core/src/autopilot.rs) as the coordinator hands it to a
// renderer: fleet/core/tests/autopilot_lap.json holds one lap of keyframes, the same
// path paused part way, and the pose the coordinator computes at every quarter second.
// The coordinator starts a pause or a drag from the pose it computes, so it must be the
// pose this renderer draws; and the eye must clear the ground by more than the 120 m the
// renderer would otherwise lift it, which would move the camera off the path.
static void check_autopilot_lap() {
  std::string me = __FILE__;
  std::string dir = me.substr(0, me.find_last_of('/') + 1);
  std::ifstream f(dir + "../../core/tests/autopilot_lap.json");
  std::stringstream ss;
  ss << f.rdbuf();
  CHECK(f.good() && ss.str().size() > 0, "fleet/core/tests/autopilot_lap.json is readable");
  if (ss.str().empty()) return;
  Json j = Json::parse(ss.str());
  const V4* tab = host_noise().tab.data();
  double min_clear = 1e9, min_baked = 1e9, worst_t = 0, max_err = 0;
  int samples = 0;
  for (const char* part : {"lap", "paused"}) {
    std::vector<Keyframe> kf;
    for (const Json& k : j.at(part).at("camera").array("camera")) {
      Keyframe x{};
      x.t = k.at("t").number("t");
      for (int c = 0; c < 3; c++) {
        x.pos[c] = k.at("pos").arr[c].num;
        x.look[c] = k.at("look").arr[c].num;
      }
      x.fov_deg = k.at("fov_deg").number("fov_deg");
      kf.push_back(x);
    }
    for (const Json& s : j.at(part).at("samples").array("samples")) {
      double t = s.at("t").number("t");
      CamPose p = camera_at(kf, t);
      for (int c = 0; c < 3; c++) {
        max_err = std::max(max_err, std::fabs(p.pos[c] - s.at("pos").arr[c].num));
        max_err = std::max(max_err, std::fabs(p.look[c] - s.at("look").arr[c].num));
      }
      max_err = std::max(max_err, std::fabs(p.fov_deg - s.at("fov_deg").number("fov_deg")));
      double ground = std::max(0.0, (double)surface_h(v2((float)p.pos[0], (float)p.pos[2]), 9, tab));
      if (p.pos[1] - ground < min_clear) { min_clear = p.pos[1] - ground; worst_t = t; }
      Ground g = relief_at(v2((float)p.pos[0], (float)p.pos[2]), relief_texel(5), tab);
      min_baked = std::min(min_baked, p.pos[1] - (double)(g.h + g.canopy));
      samples++;
    }
  }
  CHECK(samples > 200, "%d samples", samples);
  CHECK(max_err < 1e-9, "the coordinator's camera differs from the renderer's by %g", max_err);
  CHECK(min_clear > 0.15, "the eye is %.3f km above the ground at t=%.2f", min_clear, worst_t);
  CHECK(min_baked > 0.08, "the eye is %.3f km above the baked ground", min_baked);
}

int main() {
  clouds::run();
  denoise::check();
  // --- direct-stream admission (fleet/PROTOCOL.md "admission"; the same vector is in
  // src/fleet/coord/admission.rs: key 07 x 32, viewer v-3, expiry 1000)
  {
    const std::string key(32, '\x07');
    const std::string tok = "v1.1000.v-3.77RQqtaEAwJ9OBEoNeX1QubmZTlMfZcYJtIdWkCSW7Q";
    CHECK(admit_token_valid({key}, tok, 999) && admit_token_valid({key}, tok, 1000), "the coordinator's token opens a stream");
    CHECK(!admit_token_valid({key}, tok, 1001), "an expired token");
    CHECK(!admit_token_valid({std::string(32, '\x08')}, tok, 999), "another key's token");
    CHECK(admit_token_valid({std::string(32, '\x08'), key}, tok, 999), "the previous key still opens a stream");
    for (const char* bad : {"", "v1", "v1.1000.v-3", "v2.1000.v-3.77RQqtaEAwJ9OBEoNeX1QubmZTlMfZcYJtIdWkCSW7Q",
                            "v1.9999.v-3.77RQqtaEAwJ9OBEoNeX1QubmZTlMfZcYJtIdWkCSW7Q", "v1..v-3.x", "v1.1000..x"})
      CHECK(!admit_token_valid({key}, bad, 0), "refused: %s", bad);
    CHECK(admit_key_from_hex(std::string(64, '7')).size() == 32, "hex key");
    bool threw = false;
    try { admit_key_from_hex("zz"); } catch (const std::exception&) { threw = true; }
    CHECK(threw, "a bad hex key is refused");
    auto held = admit_keys_after({"a", "b"}, {"c"});
    CHECK(held.size() == 3 && held[0] == "c" && held[1] == "a", "a new key keeps the old ones after it");
    CHECK(admit_keys_after({"a", "b", "c", "d"}, {"e"}).size() == 4, "at most 4 keys");
    // A scene carries them as hex; a scene without them carries none.
    std::string with = std::string(kContractExample);
    with.insert(with.rfind('}'), ", \"admit_keys\": [\"" + std::string(64, '7') + "\"]");
    CHECK(parse_scene(with).admit_keys.size() == 1 && parse_scene(kContractExample).admit_keys.empty(), "admit_keys in a scene");
  }
  // --- access (access.h, fleet/PROTOCOL.md "Access")
  {
    CHECK(scene_access(false, "", "") == 0, "a renderer outside the fleet takes any scene");
    CHECK(scene_access(true, "", "Bearer x") == 503, "a fleet renderer without its token takes none");
    CHECK(scene_access(true, "tok-1", "") == 401, "no Authorization header");
    CHECK(scene_access(true, "tok-1", "Bearer tok-2") == 401, "another token");
    CHECK(scene_access(true, "tok-1", "Bearer tok-1x") == 401, "a longer token");
    CHECK(scene_access(true, "tok-1", "Basic tok-1") == 401, "another scheme");
    CHECK(scene_access(true, "tok-1", "Bearer ") == 401, "an empty bearer");
    CHECK(scene_access(true, "tok-1", "Bearer tok-1") == 0, "the token");
    CHECK(frames_access(true, false) == 503 && frames_access(true, true) == 0 && frames_access(false, false) == 0,
          "a fleet renderer streams nothing without an admission key");
    std::string tok;
    CHECK(admit_message("{\"admit\":\"v1.1.v-1.x\"}", &tok) && tok == "v1.1.v-1.x", "a first message's token");
    CHECK(!admit_message("{\"h\":540}", &tok) && !admit_message("not json", &tok) && !admit_message("{\"admit\":5}", &tok),
          "not an admit message");
    CHECK(scene_token_from_text("{\"cert\":\"c\",\"key\":\"k\",\"scene_token\":\"s-1\"}", true) == "s-1" &&
              scene_token_from_text("{\"cert\":\"c\",\"key\":\"k\"}", true).empty() &&
              scene_token_from_text("  s-2\n", false) == "s-2" && scene_token_from_text("{", true).empty(),
          "the token from the certificate JSON or its own file");
    // The file is read again when it changes, and a removed file authorizes nothing.
    char dir[] = "/tmp/fleet-access-XXXXXX";
    CHECK(mkdtemp(dir) != nullptr, "temp dir");
    std::string path = std::string(dir) + "/tls.json";
    SceneToken st;
    st.configure(path, true);
    CHECK(st.configured() && st.current().empty(), "configured, no file yet");
    { std::ofstream(path) << "{\"cert\":\"c\",\"key\":\"k\",\"scene_token\":\"s-1\"}"; }
    CHECK(st.current() == "s-1", "loaded");
    std::string tmp = path + ".new";
    { std::ofstream(tmp) << "{\"cert\":\"c\",\"key\":\"k\",\"scene_token\":\"s-22\"}"; }
    CHECK(rename(tmp.c_str(), path.c_str()) == 0, "rename");
    CHECK(st.current() == "s-22", "a replaced file is read again");
    unlink(path.c_str());
    CHECK(st.current().empty(), "a removed file authorizes nothing");
    rmdir(dir);
    SceneToken none;
    CHECK(!none.configured(), "no token file: not a fleet renderer");
  }
  ServerTest::still_never_reads_a_private_fleet_frame();
  ServerTest::health_reports_the_spot_notice();
  ServerTest::still_and_raw_need_the_scene_token_on_a_fleet_server();
  ServerTest::fleet_streams_ask_no_more_than_the_page();
  ServerTest::a_fleet_server_streams_once_per_viewer_and_up_to_its_cap();
  ServerTest::a_fleet_server_without_keys_streams_to_nobody();
  ServerTest::a_replaced_stream_that_stopped_reading_ends_at_once();
  // --- connections that reach no stream (access.h): the source a connection counts under, the table
  {
    auto v4 = [](const char* a) {
      sockaddr_in s{};
      s.sin_family = AF_INET;
      inet_pton(AF_INET, a, &s.sin_addr);
      return pending_source((const sockaddr*)&s, sizeof s);
    };
    auto v6 = [](const char* a) {
      sockaddr_in6 s{};
      s.sin6_family = AF_INET6;
      inet_pton(AF_INET6, a, &s.sin6_addr);
      return pending_source((const sockaddr*)&s, sizeof s);
    };
    CHECK(!v4("198.51.100.7").empty() && v4("198.51.100.7") != v4("198.51.100.8") && v6("::ffff:198.51.100.7") == v4("198.51.100.7"),
          "an IPv4 source is its address, mapped or not");
    CHECK(!v6("2001:db8:1:2::5").empty() && v6("2001:db8:1:2::5") == v6("2001:db8:1:2:ffff:ffff:ffff:ffff") &&
              v6("2001:db8:1:2::5") != v6("2001:db8:1:3::5") && v6("c633:6407::1") != v4("198.51.100.7"),
          "an IPv6 source is its /64");
    bool relays_uncounted = true;
    for (const char* a : {"127.0.0.1", "10.0.2.2", "172.16.0.1", "172.31.255.1", "192.168.1.1", "100.64.0.1", "169.254.169.254"})
      relays_uncounted = relays_uncounted && v4(a).empty() && v6(("::ffff:" + std::string(a)).c_str()).empty();
    for (const char* a : {"::1", "fd00:ec2::254", "fc00::1", "fe80::1"}) relays_uncounted = relays_uncounted && v6(a).empty();
    CHECK(relays_uncounted && !v4("172.32.0.1").empty() && !v4("100.128.0.1").empty(),
          "loopback, private and link-local sources (this host's relays) are counted only in all");
    sockaddr_un unix_peer{};
    unix_peer.sun_family = AF_UNIX;
    CHECK(pending_source((const sockaddr*)&unix_peer, sizeof unix_peer).empty() && pending_source(nullptr, 0).empty(),
          "another family, or no address, is counted only in all");
    PendingTable t(3, 2);
    std::string a = v4("198.51.100.7"), b = v4("198.51.100.8");
    CHECK(t.take(a) && t.take(a) && !t.take(a) && t.from(a) == 2, "a source holds at most its cap");
    CHECK(t.take("") && !t.take(b) && t.size() == 3, "past the cap in all nothing is taken");
    {
      PendingPlace p(&t, a);  // a place handed over, as start_connection does
      t.give_back(a);         // the second of a's two
    }
    CHECK(t.size() == 1 && t.from(a) == 0, "places are given back by owner or by hand (%zu, %zu)", t.size(), t.from(a));
    {
      CHECK(t.take(b), "a freed place is taken again");
      PendingPlace p(&t, b);
      p.release();
      p.release();
      CHECK(t.size() == 1 && t.from(b) == 0, "a released place is given back once");
    }
    CHECK(t.size() == 1, "and not again when its owner goes (%zu)", t.size());
  }
  ServerTest::idle_connections_past_the_cap_are_refused_while_a_viewer_streams();
  ServerTest::one_source_cannot_take_every_pending_place();
  ServerTest::pending_places_are_given_back_after_timeouts_and_failed_handshakes();
  ServerTest::fleet_streams_serve_mid();
  // --- stream qualities (h264.h, nvenc.h): the names, the encoder keys and the rate table
  {
    CHECK(quality_from_name("lo") == kQualityLo && quality_from_name("mid") == kQualityMid &&
              quality_from_name("std") == kQualityStd && quality_from_name("hi") == kQualityHi && quality_from_name("max") == -1,
          "the quality names (mid is %d)", quality_from_name("mid"));
    for (int q = 0; q < kQualityCount; q++) {
      CHECK(quality_from_name(quality_name(q)) == q, "quality %d's name %s reads back", q, quality_name(q));
      CHECK(encoder_key_height(encoder_key(1080, q)) == 1080 && encoder_key_quality(encoder_key(1080, q)) == q &&
                encoder_key(1080, q) < encoder_key(1082, kQualityLo),
            "an encoder key holds height and quality %d, ordered by height first", q);
    }
    unsetenv("ENC_BPP");
    auto rate = [](int q, int w, int h) { return H264Encoder::rate_bps(q, w, h, 30); };
    CHECK(rate(kQualityMid, 656, 376) == 3329856, "mid is 0.45 bits per pixel: %u", rate(kQualityMid, 656, 376));
    CHECK(rate(kQualityMid, 146, 50) == 300000, "mid's floor is 0.3 Mbit/s: %u", rate(kQualityMid, 146, 50));
    CHECK(rate(kQualityMid, 1936, 1096) == 20000000, "mid's cap is 20 Mbit/s: %u", rate(kQualityMid, 1936, 1096));
    CHECK(rate(kQualityLo, 656, 376) == 1849920 && rate(kQualityStd, 656, 376) == 5919744 && rate(kQualityHi, 656, 376) == 29598720,
          "lo, std and hi keep their rates: %u %u %u", rate(kQualityLo, 656, 376), rate(kQualityStd, 656, 376),
          rate(kQualityHi, 656, 376));
    CHECK(H264Encoder::preset(kQualityLo) == 6 && H264Encoder::preset(kQualityMid) == 6 && H264Encoder::preset(kQualityStd) == 6 &&
              H264Encoder::preset(kQualityHi) == 4,
          "preset P4 for hi, P6 for the rest");
  }
  // --- stream limits (access.h): the viewer a token names, who may ask q=hi, the table
  {
    CHECK(admit_token_viewer("v1.1000.v-3.77RQ") == "v-3" && admit_token_viewer("v1.1000.aggregator-ab.x") == "aggregator-ab" &&
              admit_token_viewer("v1.1000.x") == "" && admit_token_viewer("v2.1000.v-3.x") == "" && admit_token_viewer("") == "",
          "the viewer a token names");
    CHECK(fleet_max_quality("v-3") == kQualityStd && fleet_max_quality("aggregator") == kQualityStd &&
              fleet_max_quality("aggregator-") == kQualityStd && fleet_max_quality("aggregator-1f") == kQualityHi,
          "q=hi for an aggregator's token");
    StreamTable t(2);
    int stopped_a = 0, stopped_b = 0;
    uint64_t a = 0, b = 0, c = 0, d = 0;
    CHECK(t.open("v-1", [&] { stopped_a++; }, &a) && t.open("v-1", [&] { stopped_b++; }, &b) && stopped_a == 1 && t.size() == 2,
          "a viewer's second stream stops its first, which stays counted until it closes");
    CHECK(!t.open("v-2", [] {}, &c), "the cap counts a stopped stream that has not closed");
    CHECK(t.open("v-1", [] {}, &d) && stopped_a == 1 && stopped_b == 1, "each stream is stopped once");
    t.close(a);
    t.close(b);
    CHECK(t.size() == 1 && t.open("v-2", [] {}, &c), "closed streams free their places");
    t.close(a);
    CHECK(t.size() == 2, "closing twice frees nothing more");
    uint64_t e = 0;
    t.close(d);
    CHECK(t.open("v-1", [] {}, &e) && t.size() == 2, "a viewer whose stream closed opens a new one in its place");
    CHECK(MAX_FLEET_STREAMS == 512, "the cap src/fleet/coord/admission.rs checks");
  }
  // The tallest stream a fleet server sends is the page's tallest ask.
  {
    auto layout = source_lines("../../web/core/layout.ts");
    std::smatch m;
    int tallest = -1;
    for (const std::string& l : layout)
      if (std::regex_search(l, m, std::regex(R"(STREAM_HEIGHTS = \[([0-9, ]+)\])"))) {
        std::string list = m[1];
        tallest = atoi(list.substr(list.find_last_of(',') + 1).c_str());
      }
    CHECK(tallest == FLEET_MAX_STREAM_H, "fleet/web/core/layout.ts STREAM_HEIGHTS ends at %d, the renderer allows %d", tallest,
          FLEET_MAX_STREAM_H);
  }
  // Ordering of access checks in the server's request and stream handlers.
  {
    auto src = source_lines("../src/server.cpp");
    auto find_from = [&](long from, const std::string& needle) -> long {
      for (size_t i = from < 0 ? 0 : (size_t)from; i < src.size(); i++)
        if (src[i].find(needle) != std::string::npos) return (long)i;
      return -1;
    };
    long scene = find_from(0, "path == \"/scene\" || path == \"/budget\"");
    long access = find_from(scene, "refuse_without_scene_token(c, hdr)");
    long body = find_from(scene, "c.read(tmp, sizeof tmp)");
    long post = find_from(scene, "p_.post_scene(body");
    CHECK(scene >= 0 && access > scene && body > access && post > access,
          "POST /scene and /budget check the scene token before they read or apply a body (%ld %ld %ld %ld)", scene, access, body, post);
    long frames = find_from(0, "path == \"/frames\" && method == \"GET\"");
    long gate = find_from(frames, "frames_access(fleet(), p_.requires_admit())");
    long upgrade = find_from(frames, "return websocket(");
    CHECK(frames >= 0 && gate > frames && upgrade > gate, "/frames waits for a scene's keys before it upgrades (%ld %ld %ld)", frames,
          gate, upgrade);
    CHECK(find_from(0, "\"admit\"") < 0, "no direct token is read from the URL");
    long ws = find_from(0, "void Server::websocket(");
    long needs = find_from(ws, "p_.requires_admit()");
    long first = find_from(needs, "admit_message(first, &token) || !p_.admits(token)");
    long sub = find_from(ws, "p_.subscribe(h, q)");
    CHECK(ws >= 0 && needs > ws && first > needs && sub > first,
          "a stream that needs a direct token reads it from the first message before it subscribes (%ld %ld %ld %ld)", ws, needs, first,
          sub);
    // One deadline per phase (tls_check.h tests the deadline itself): the request head, the
    // admission message of /frames and /mirror, and none once a stream runs.
    long handle = find_from(0, "void Server::handle(Conn& c,");
    long head_deadline = find_from(handle, "c.set_read_deadline_ms(std::max(1, request_ms))");
    long head_read = find_from(handle, "c.read(tmp, sizeof tmp)");
    long admit_deadline = find_from(needs, "c.set_read_deadline_ms(admit_wait_ms_)");
    long cleared = find_from(first, "c.set_read_deadline_ms(0)");
    long mirror = find_from(0, "path == \"/mirror\"");
    long mirror_deadline = find_from(mirror, "c.set_read_deadline_ms(admit_wait_ms_)");
    long mirror_read = find_from(mirror, "read_ws_message(c, &op, &first)");
    CHECK(handle >= 0 && head_deadline > handle && head_read > head_deadline && admit_deadline > needs && admit_deadline < first &&
              cleared > first && cleared < sub && mirror_deadline > mirror && mirror_read > mirror_deadline,
          "reads run under one deadline per phase (%ld %ld %ld %ld %ld %ld %ld)", head_deadline, head_read, admit_deadline, cleared,
          mirror, mirror_deadline, mirror_read);
  }

  check_autopilot_lap();
  // --- WebSocket handshake (RFC 6455 section 1.3 example)
  CHECK(ws_accept("dGhlIHNhbXBsZSBub25jZQ==") == "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=", "got %s",
        ws_accept("dGhlIHNhbXBsZSBub25jZQ==").c_str());
  CHECK(base64("f") == "Zg==" && base64("fo") == "Zm8=" && base64("foo") == "Zm9v", "base64");
  {
    std::string f = ws_frame(2, std::string(300, 'x').data(), 300);
    CHECK((uint8_t)f[0] == 0x82 && (uint8_t)f[1] == 126 && (uint8_t)f[2] == 1 && (uint8_t)f[3] == 44 && f.size() == 304,
          "ws frame with 16-bit length");
  }

  // --- FCVF header: exact bytes and round trip
  {
    uint8_t h[FCVF_HEADER_BYTES];
    fcvf_header(h, true, 0x0102, 0x0304, 12.5, 0xA1B2C3D4u);
    const uint8_t expect_t[8] = {0, 0, 0, 0, 0, 0, 0x29, 0x40};  // 12.5 as f64 LE
    CHECK(memcmp(h, "FCVF", 4) == 0 && h[4] == 1 && h[5] == 1, "magic/version/flags");
    CHECK(h[6] == 0x02 && h[7] == 0x01 && h[8] == 0x04 && h[9] == 0x03, "width/height LE");
    CHECK(memcmp(h + 10, expect_t, 8) == 0, "t f64 LE");
    CHECK(h[18] == 0xD4 && h[19] == 0xC3 && h[20] == 0xB2 && h[21] == 0xA1, "frame u32 LE");
    FcvfHeader p;
    CHECK(fcvf_parse(h, sizeof h, &p) && p.keyframe && p.w == 0x0102 && p.h == 0x0304 && p.t == 12.5 &&
              p.frame == 0xA1B2C3D4u,
          "round trip");
  }

  // --- codec string from an SPS
  {
    const uint8_t au[] = {0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0, 0, 0, 1, 0x68, 0xEB, 0xE3};
    size_t len = 0;
    long off = find_sps(au, sizeof au, &len);
    CHECK(off == 4 && len == 6, "find_sps off=%ld len=%zu", off, len);
    CHECK(avc_codec_string(au + off, len) == "avc1.640028", "%s", avc_codec_string(au + off, len).c_str());
  }

  // --- reordering an SPS declares (fleet/web/core/test/sps.test.ts has the same fixtures)
  {
    auto bytes = [](const char* hex) {
      std::vector<uint8_t> v;
      for (size_t i = 0; hex[i] && hex[i + 1]; i += 2) v.push_back((uint8_t)strtoul(std::string(hex + i, 2).c_str(), nullptr, 16));
      return v;
    };
    // The renderer's SPS before bitstreamRestrictionFlag (staging, h=360): no restriction.
    auto old = bytes("6764001eac2b2014863f2e02d404040500000303e80000ea6084");
    SpsReorder r = sps_reorder(old.data(), old.size());
    CHECK(r.parsed && !r.restriction && r.max_num_ref_frames == 3, "old renderer SPS: parsed %d restriction %d refs %u",
          (int)r.parsed, (int)r.restriction, r.max_num_ref_frames);
    // The same SPS with the restriction added (read by ffmpeg's trace_headers as 0 and 3).
    auto fixed = bytes("6764001eac2b2014863f2e02d404040500000303e80000ea608da0804248");
    r = sps_reorder(fixed.data(), fixed.size());
    CHECK(r.parsed && r.restriction && r.max_num_reorder_frames == 0 && r.max_dec_frame_buffering == 3,
          "restricted SPS: parsed %d restriction %d reorder %u dec %u", (int)r.parsed, (int)r.restriction,
          r.max_num_reorder_frames, r.max_dec_frame_buffering);
    // x264 with 3 B-frames (POC type 0), and with NAL HRD parameters before the restriction.
    auto bf = bytes("6764000dacd941419f9f0110000003001000000303c0f1429960");
    r = sps_reorder(bf.data(), bf.size());
    CHECK(r.parsed && r.restriction && r.max_num_reorder_frames == 2 && r.max_dec_frame_buffering == 4, "x264 -bf 3");
    auto hrd = bytes("67640014acb202833f3e022000000300200000079c04001e848003d09c58600f142a48");
    r = sps_reorder(hrd.data(), hrd.size());
    CHECK(r.parsed && r.restriction && r.max_num_reorder_frames == 0 && r.max_dec_frame_buffering == 3, "x264 nal-hrd");
    // No VUI at all.
    auto novui = bytes("6764001eac2b2014863f2a");
    r = sps_reorder(novui.data(), novui.size());
    CHECK(r.parsed && !r.restriction, "no VUI");
    // Truncated, a stray bit after the VUI, and a PPS: not a whole SPS.
    r = sps_reorder(fixed.data(), 12);
    CHECK(!r.parsed, "truncated SPS parsed");
    auto stray = fixed;
    stray.back() |= 0x01;
    r = sps_reorder(stray.data(), stray.size());
    CHECK(!r.parsed, "stray bit parsed");
    const uint8_t pps[] = {0x68, 0xee, 0x3c, 0xb0};
    CHECK(!sps_reorder(pps, sizeof pps).parsed, "PPS parsed as an SPS");
  }

  // --- JPEG: markers, and a flat image codes small (the decode is checked with ffmpeg in the PR)
  {
    std::vector<uint8_t> px(37 * 21 * 4, 128);
    std::string j = jpeg_encode(px.data(), 37, 21, 90);
    CHECK(j.size() > 600 && (uint8_t)j[0] == 0xFF && (uint8_t)j[1] == 0xD8 && (uint8_t)j[j.size() - 2] == 0xFF &&
              (uint8_t)j[j.size() - 1] == 0xD9 && j.size() < 1200,
          "SOI/EOI and size %zu", j.size());
  }

  // --- scene parsing
  {
    Scene s = parse_scene(kContractExample);
    CHECK(s.epoch_unix_ms == 1761100000000LL && s.rect.x == 0.5 && s.rect.w == 0.0625, "fields");
    CHECK(s.camera.size() == 2 && s.words.size() == 1 && s.words[0].text == "HELLO" && s.lights.size() == 1, "lists");
    Scene e = parse_scene(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
        "camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5,"words":[],"lights":[]})");
    CHECK(e.words.empty() && e.lights.empty(), "empty words and lights parse");
    Scene lc = parse_scene(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
        "camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5,"words":[{"text":"hi é!","t":1}]})");
    CHECK(lc.words.size() == 1 && lc.words[0].text == "hi !", "text filtered to ASCII: '%s'", lc.words[0].text.c_str());
    auto bad = [](const char* j) {
      try { parse_scene(j); } catch (const std::exception&) { return true; }
      return false;
    };
    CHECK(bad("{}"), "empty object rejected");
    Scene b = parse_scene(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7,"camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5,"budget":400000})");
    CHECK(b.budget == 400000 && e.budget == 0, "budget parsed, absent means 0");
    CHECK(bad(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7,"camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5,"budget":5})"),
          "budget below 10000 rejected");
    CHECK(bad(R"({"epoch_unix_ms":0,"rect":{"x":0.9,"y":0,"w":0.2,"h":1},"image_aspect":1.7,"camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5})"),
          "rect outside the image rejected");
    CHECK(bad(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7,"camera":[],"time_of_day":0.5})"),
          "no keyframes rejected");
    CHECK(bad(R"({"epoch_unix_ms":0.5,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7,"camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5})"),
          "fractional epoch rejected");
    CHECK(bad(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7,"camera":[{"t":0,"pos":[0,1],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5})"),
          "pos with 2 numbers rejected");
  }

  // --- weather: keys parsed, eased between them, held outside them, in the hold key
  {
    const char* head = R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
        "camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60}],"time_of_day":0.5,"weather":)";
    auto with = [&](const char* w) { return std::string(head) + w + "}"; };
    Scene s = parse_scene(with(R"([{"t":10,"cover":1,"towers":1,"rays":1,"snow_line_km":0.5},{"t":0}])"));
    CHECK(s.weather.size() == 2 && s.weather[0].t == 0 && s.weather[1].towers == 1, "weather keys sorted by t");
    CHECK(s.weather[0].cover == 0.5 && s.weather[0].towers == 0 && s.weather[0].rays == 0 && s.weather[0].snow_line_km == 1.6,
          "absent weather fields take the defaults");
    WeatherKey m = weather_at(s.weather, 5), a = weather_at(s.weather, -3), b = weather_at(s.weather, 99);
    CHECK(std::fabs(m.cover - 0.75) < 1e-12 && std::fabs(m.snow_line_km - 1.05) < 1e-12, "halfway eases halfway");
    WeatherKey q = weather_at(s.weather, 2.5);
    CHECK(q.towers > 0.0 && q.towers < 0.25, "eased, not linear, a quarter of the way (%g)", q.towers);
    CHECK(a.cover == 0.5 && b.cover == 1 && b.rays == 1, "held before the first and after the last key");
    CHECK(weather_at({}, 3).cover == 0.5 && weather_at({}, 3).snow_line_km == 1.6, "no keys: the defaults");
    auto bad = [&](const char* w) {
      try { parse_scene(with(w)); } catch (const std::exception&) { return true; }
      return false;
    };
    CHECK(bad(R"([{"t":0,"cover":1.5}])") && bad(R"([{"t":0,"snow_line_km":-1}])") && bad(R"([{"cover":0.2}])") &&
              bad(R"({"t":0})"),
          "out-of-range field, missing t and a non-array refused");
    // a held frame's key and parameters follow the weather at the hold's start
    Scene h = s;
    h.camera = {Keyframe{0, {0, 1, 0}, {0, 1, 1}, 60}, Keyframe{100, {0, 1, 0}, {0, 1, 1}, 60}};
    Tile tl = tile_geometry(Rect{}, 16.0 / 9.0, 90);
    uint64_t k1, k2;
    bool held;
    FrameParams p1 = build_frame(h, tl, 20, &k1, &held);
    CHECK(held && p1.cloud_cover == 0.5f && p1.cloud_top == 5.6f && p1.snow_line == 1.6f, "a hold draws its start's weather");
    Scene h2 = h;
    h2.weather[0].cover = 0.2;
    build_frame(h2, tl, 20, &k2, &held);
    CHECK(k1 != k2, "the weather is in the hold key");
    Scene mv = s;
    mv.camera = {Keyframe{0, {0, 1, 0}, {0, 1, 1}, 60}, Keyframe{100, {5, 1, 0}, {5, 1, 1}, 60}};
    FrameParams p2 = build_frame(mv, tl, 10, &k2, &held);
    CHECK(!held && p2.cloud_cover == 1.0f && std::fabs(p2.cloud_top - 9.6f) < 1e-5f && p2.rays == 1.0f && p2.snow_line == 0.5f,
          "a moving frame draws the weather at its own time");
  }

  // --- time of day keys: the light of a frame depends on its scene time, not on when a scene arrived
  {
    // A tile's scene as the coordinator posts it during a night flight from t=100 to t=120:
    // `time_of_day` is the value at the post, the keys are the flight's.
    auto posted = [&](double tod, const char* keys, const char* cam_to) {
      return parse_scene(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
          "camera":[{"t":0,"pos":[0,1,0],"look":[0,1,1],"fov_deg":60},{"t":200,"pos":)" + std::string(cam_to) +
                         R"(,"look":[0,1,1],"fov_deg":60}],"time_of_day":)" + std::to_string(tod) + keys + "}");
    };
    const char* flight = R"(,"time_of_day_keys":[{"t":120,"time_of_day":0.205},{"t":100,"time_of_day":0.797},
        {"t":107,"time_of_day":0.815},{"t":113,"time_of_day":0.185}])";
    const char* arrived = R"(,"time_of_day_keys":[{"t":120,"time_of_day":0.205}])";
    const char* moving = "[5,1,0]";
    Tile tl = tile_geometry(Rect{}, 16.0 / 9.0, 90);
    uint64_t k1, k2;
    bool held;
    auto light = [&](const Scene& s, double t) {
      FrameParams p = build_frame(s, tl, t, &k1, &held);
      return std::array<float, 4>{p.sun_dir.x, p.sun_dir.y, p.sun_dir.z, p.exposure};
    };
    // Tiles that took the flight's scene at different seconds of it.
    Scene early = posted(0.797, flight, moving), late = posted(0.92, flight, moving);
    CHECK(early.time_of_day_keys.size() == 4 && early.time_of_day_keys[0].t == 100, "time of day keys sorted by t");
    bool same = true, forward = true;
    double last = 0;
    for (int f = 98 * 30; f <= 122 * 30; f++) {
      double t = f / 30.0;
      same = same && light(early, t) == light(late, t);
      double tod = time_of_day_at(early, t), on = tod < 0.5 ? tod + 1 : tod;
      forward = forward && on >= last && (last == 0 || on - last < 0.0021);
      last = on;
    }
    CHECK(same, "every frame of a night flight has one sun and one exposure whichever post a tile has");
    CHECK(forward, "the day moves forward through midnight, no step over 0.0021 of a day a frame");
    // The scalar's value at the frame, as a renderer without the keys is posted it.
    CHECK(std::fabs(time_of_day_at(early, 110) - 0.0) < 1e-9 || std::fabs(time_of_day_at(early, 110) - 1.0) < 1e-9,
          "halfway through the dark is midnight (%g)", time_of_day_at(early, 110));
    // A late or lost post: past the last key the arrival's light holds, which is also what
    // the scene posted on arrival gives.
    Scene stay = posted(0.205, arrived, moving);
    CHECK(light(early, 120) == light(stay, 120) && light(early, 170) == light(stay, 170) && time_of_day_at(early, 170) == 0.205,
          "past the last key the light holds");
    CHECK(time_of_day_at(early, 3) == 0.797, "before the first key it holds the first");
    // An old coordinator sends no keys (or null, or none): time_of_day as before.
    CHECK(light(posted(0.4, "", moving), 110) == light(posted(0.4, R"(,"time_of_day_keys":[])", moving), 110) &&
              light(posted(0.4, R"(,"time_of_day_keys":null)", moving), 110) == light(posted(0.4, "", moving), 7) &&
              time_of_day_at(posted(0.4, "", moving), 110) == 0.4,
          "without keys time_of_day is the light of every frame");
    // A held camera (a borrowed tile): the light goes on through the flight, and the hold
    // accumulates again once it stands still.
    const char* still = "[0,1,0]";
    Scene h = posted(0.797, flight, still);
    build_frame(h, tl, 50, &k1, &held);
    CHECK(held && k1 != 0, "a hold under a still light is a hold");
    FrameParams p1 = build_frame(h, tl, 110, &k2, &held);
    CHECK(!held && k2 == 0 && p1.hold == 0 && p1.layer_t == 0, "a hold under a moving light accumulates nothing");
    CHECK(light(h, 110) == light(early, 110), "and its light is the other tiles'");
    build_frame(h, tl, 130, &k2, &held);
    CHECK(held && k2 != 0 && k2 != k1, "after the flight the hold starts again");
    build_frame(posted(0.205, arrived, still), tl, 130, &k1, &held);
    CHECK(k1 == k2, "the scene posted on arrival does not start it over");
    Scene ref = held_reference(early, 110);
    FrameParams pr = build_frame(ref, tl, 500, &k1, &held);
    CHECK(held && pr.sun_dir.y == light(early, 110)[1], "a frame's held reference keeps the frame's light");
    auto bad = [&](const char* k) {
      try { posted(0.5, k, moving); } catch (const std::exception&) { return true; }
      return false;
    };
    CHECK(bad(R"(,"time_of_day_keys":[{"t":0,"time_of_day":1.2}])") && bad(R"(,"time_of_day_keys":[{"t":0}])") &&
              bad(R"(,"time_of_day_keys":[{"time_of_day":0.2}])") && bad(R"(,"time_of_day_keys":{"t":0})"),
          "an out-of-range time of day, a missing field and a non-array are refused");
  }

  // --- camera: keyframes are hit exactly, outside the range the nearest holds, holds detected
  {
    Scene s = two_holds();
    CamPose a = camera_at(s.camera, -3);
    CHECK(a.held && a.pos[0] == 0 && a.hold_start == 0, "before the first keyframe holds it");
    CamPose b = camera_at(s.camera, 2.5);
    CHECK(b.held && b.hold_start == 0 && b.pos[0] == 0, "equal keyframes 0..5 are a hold from t=0");
    CamPose c = camera_at(s.camera, 7.5);
    CHECK(!c.held && c.pos[0] > 0 && c.pos[0] < 10, "moving between 5 and 10: x=%f", c.pos[0]);
    CamPose d = camera_at(s.camera, 10);
    CHECK(d.held && d.pos[0] == 10 && d.hold_start == 10, "keyframe at 10 starts the hold");
    CamPose e = camera_at(s.camera, 99);
    CHECK(e.held && e.pos[0] == 10 && e.hold_start == 10, "after the last keyframe the trailing hold continues");
    // eases into and out of holds: velocity near the ends of the move is small
    double v0 = (camera_at(s.camera, 5.01).pos[0] - camera_at(s.camera, 5.0).pos[0]) / 0.01;
    double vm = (camera_at(s.camera, 7.51).pos[0] - camera_at(s.camera, 7.5).pos[0]) / 0.01;
    CHECK(v0 < 0.1 && vm > 2.0, "ease out of a hold: v0=%f vmid=%f", v0, vm);
    // Catmull-Rom passes through an interior keyframe of a moving run
    Scene m;
    for (int i = 0; i < 4; i++) m.camera.push_back(Keyframe{(double)i, {(double)i * i, 1, 0}, {0, 1, 10}, 60});
    CHECK(std::fabs(camera_at(m.camera, 2.0).pos[0] - 4.0) < 1e-12, "passes through keyframes");
    CHECK(std::fabs(camera_at(m.camera, 1.5).fov_deg - 60) < 1e-12, "fov linear");
  }

  // --- tile geometry: a grid of rects covers the whole-image pixel grid with no gaps
  {
    for (int h : {135, 136, 180, 240, 360}) {
      int cols = 16, rows = 9;
      Tile first = tile_geometry(Rect{0, 0, 1.0 / cols, 1.0 / rows}, 16.0 / 9, h);
      bool ok = true;
      for (int r = 0; r < rows; r++)
        for (int c = 0; c < cols; c++) {
          Tile t = tile_geometry(Rect{(double)c / cols, (double)r / rows, 1.0 / cols, 1.0 / rows}, 16.0 / 9, h);
          if (t.full_w != first.full_w || t.full_h != first.full_h) ok = false;
          if (t.w % 2 || t.h % 2) ok = false;
          if (c + 1 < cols) {
            Tile n = tile_geometry(Rect{(double)(c + 1) / cols, (double)r / rows, 1.0 / cols, 1.0 / rows}, 16.0 / 9, h);
            if (n.x0 > t.x0 + t.w || n.x0 < t.x0 + t.w - 1) ok = false;  // no gap, at most one pixel of overlap
          } else if (t.x0 + t.w < t.full_w) ok = false;
          if (r + 1 < rows) {
            Tile n = tile_geometry(Rect{(double)c / cols, (double)(r + 1) / rows, 1.0 / cols, 1.0 / rows}, 16.0 / 9, h);
            if (n.y0 > t.y0 + t.h || n.y0 < t.y0 + t.h - 1) ok = false;
          } else if (t.y0 + t.h < t.full_h) ok = false;
        }
      CHECK(ok, "16x9 grid at h=%d tiles the whole image", h);
    }
    Tile whole = tile_geometry(Rect{0, 0, 1, 1}, 16.0 / 9, 540);
    Tile q = tile_geometry(Rect{0.5, 0.5, 0.5, 0.5}, 16.0 / 9, 270);
    CHECK(whole.full_w == q.full_w && whole.full_h == q.full_h && q.x0 == 480 && q.y0 == 270 && q.w == 480 && q.h == 270,
          "2x2 quarter: full %dx%d at %d,%d size %dx%d", q.full_w, q.full_h, q.x0, q.y0, q.w, q.h);
  }

  // --- the hold seed is a function of the scene and the hold, never of the rect or of when we start
  {
    Scene s = two_holds();
    s.time_of_day = 0.4;
    s.image_aspect = 16.0 / 9;
    uint64_t k1, k2, k3, k4;
    bool h1, h2, h3, h4;
    Tile a = tile_geometry(Rect{0, 0, 0.5, 0.5}, 16.0 / 9, 270);
    Tile b = tile_geometry(Rect{0.5, 0.5, 0.5, 0.5}, 16.0 / 9, 270);
    FrameParams pa = build_frame(s, a, 1.0, &k1, &h1);
    FrameParams pb = build_frame(s, b, 4.0, &k2, &h2);
    CHECK(h1 && h2 && k1 == k2 && pa.seed == pb.seed && pa.layer_t == pb.layer_t, "same hold, other rect and t: same seed");
    FrameParams pc = build_frame(s, a, 12.0, &k3, &h3);
    CHECK(h3 && k3 != k1, "another hold has another seed");
    s.time_of_day = 0.41;
    build_frame(s, a, 1.0, &k4, &h4);
    CHECK(k4 != k1, "time of day is part of the hold");
    uint64_t km;
    bool hm;
    FrameParams pm = build_frame(s, a, 7.0, &km, &hm);
    CHECK(!hm && km == 0 && pm.hold == 0, "moving camera is not a hold");
    (void)pc;
  }
  {
    // Lakes: somewhere in the basins around the golden-hour view the water
    // stands above the carved floor, and an eye placed at the lake's level is
    // lifted 120 m above the water, not above the lake bed.
    const V4* tab = host_noise().tab.data();
    float bx = 0, bz = 0, bw = 0, bg = 0;
    bool found = false;
    for (float z = -120.0f; z <= -60.0f && !found; z += 0.25f)
      for (float x = -60.0f; x <= 0.0f && !found; x += 0.25f) {
        float w;
        float g = terrain_from(v2(x, z), macro_direct(v2(x, z), tab), 9, tab, &w);
        if (w > 0.0f && g < w - 0.005f) { found = true; bx = x; bz = z; bw = w; bg = g; }
      }
    CHECK(found, "a lake (water above its bed, above sea level) near the golden-hour view");
    CHECK(surface_h(v2(bx, bz), 9, tab) == bw, "the surface over a lake is its water");
    Scene s;
    s.rect = {0, 0, 1, 1};
    s.camera.push_back(Keyframe{0, {bx, bg, bz}, {bx + 5, bg, bz + 5}, 60});
    uint64_t k;
    bool held;
    Tile t = tile_geometry(s.rect, 16.0 / 9, 180);
    FrameParams p = build_frame(s, t, 0.0, &k, &held);
    double alt = p.cam.pos.y + (bx * bx + bz * bz) / (2.0 * PLANET_R);
    CHECK(alt >= bw + 0.1199, "an eye at a lake is lifted 120 m above its water");
  }
  {
    // The sky clock in Pacific time across both changes of 2026 and 2027, at
    // the exact seconds (values from tzdata's America/Los_Angeles).
    struct { int64_t t; const char* want; } c[] = {
        {1772963999, "01:59:59 PST"}, {1772964000, "03:00:00 PDT"},   // 2026-03-08 10:00 UTC
        {1793523599, "01:59:59 PDT"}, {1793523600, "01:00:00 PST"},   // 2026-11-01 09:00 UTC
        {1805018399, "01:59:59 PST"}, {1805018400, "03:00:00 PDT"},   // 2027-03-14
        {1825577999, "01:59:59 PDT"}, {1825578000, "01:00:00 PST"},   // 2027-11-07
        {1767225600, "16:00:00 PST"},                                 // 2026-01-01 00:00 UTC
        {1784160000, "17:00:00 PDT"},                                 // 2026-07-16 00:00 UTC
    };
    for (auto& k : c) {
      std::string got = pacific_clock(k.t);
      CHECK(got == k.want, "pacific_clock(%lld) = %s, want %s", (long long)k.t, got.c_str(), k.want);
    }
  }
  {
    // The grid-wide budget: a schedule gives every slot one budget, the same
    // for every tile that was given the same entries; the fit and the ladder.
    BudgetSchedule a, b;
    double x, y;
    CHECK(!a.at(10, &x), "an empty schedule names no budget");
    a.add(100, 4e5);
    a.add(160, 8e5);
    b.add(160, 8e5);  // posted in another order
    b.add(100, 4e5);
    bool same = true;
    for (long long k = 90; k < 200; k++) {
      bool ha = a.at(k, &x), hb = b.at(k, &y);
      same = same && ha == hb && (!ha || x == y);
    }
    CHECK(same, "two tiles with the same entries use the same budget at every slot");
    BudgetSchedule c;
    c.add(100, 4e5);
    c.add(160, 8e5);
    CHECK(c.at(159, &x) && x == 4e5 && c.at(160, &x) && x == 8e5, "a budget takes effect exactly at its slot");
    c.add(200, 9e5);
    c.add(200, 5e5);
    CHECK(c.at(210, &x) && x == 5e5, "a later entry for the same slot replaces it");
    {
      // every_pixel: a tile whose own fit lets it draw every pixel draws one
      // sample on each at any drawn size, and nothing more; without it, the
      // grid's budget as posted.
      BudgetSchedule e;
      bool ep = true;
      e.add(100, 2.1e5);
      e.add(130, 2.1e5, true);
      e.add(170, 2.1e5, false);
      CHECK(e.at(120, &x, &ep) && !ep && e.at(130, &x, &ep) && ep && e.at(169, &x, &ep) && ep && e.at(170, &x, &ep) && !ep,
            "every_pixel takes effect at its slot and a later entry ends it");
      bool all = true;
      for (double px : {300000.0, 550896.0, 571120.0, 645018.0, 1.2e6}) {
        double b = effective_budget(2.1e5, true, px);
        all = all && stride_for(b / px) == 1 && samples_for(b, px) == px && b == std::max(2.1e5, every_pixel_budget(px));
        all = all && effective_budget(2.1e5, false, px) == 2.1e5;
        all = all && effective_budget(4e6, true, px) == 4e6;  // the grid's already draws every pixel
      }
      CHECK(all, "every_pixel draws one sample on every drawn pixel at any size, never fewer than the grid's");
      BudgetSchedule f;
      f.add(100, 2.1e5, true);
      BudgetSchedule g = schedule_after_scene(f, false, false, 140);
      CHECK(g.at(0, &x, &ep) && x == 2.1e5 && ep, "a new clock keeps every_pixel with the budget in force");
    }
    {
      // Review of #1565: /health's budget_every_pixel came from the cost model's size
      // checkpoint (fit_px_, moved only past 1%), not the size last drawn, so a tile 0.8%
      // taller reported a budget under the one that draws its every pixel and was granted
      // stride 1 its fit did not reach. The Pipeline needs a GPU; pin the field's source.
      std::string me = __FILE__;
      std::string dir = me.substr(0, me.find_last_of('/') + 1);
      std::ifstream pf(dir + "../src/pipeline.cpp");
      std::stringstream ps;
      ps << pf.rdbuf();
      std::string src = ps.str();
      size_t at = src.find("\\\"budget_every_pixel\\\":");
      std::string line = at == std::string::npos ? "" : src.substr(at, src.find('\n', at) - at);
      CHECK(!line.empty() && line.find("every_pixel_budget(used_px_)") != std::string::npos,
            "budget_every_pixel is reported from the last frame's drawn pixels: %s", line.c_str());
    }
    CHECK(std::fabs(budget_fit(1e6, 20.0, 1000.0 / 30) - 1e6 * 0.7 * (1000.0 / 30) / 20.0) < 1, "fit at 70%% of a slot");
    CHECK(ladder_floor(250000) == 250000 && ladder_floor(297302) == 297302 && ladder_floor(297300) == 250000 &&
              ladder_floor(1e6) == 1000000 && ladder_floor(10) == 62500,
          "ladder: %.0f %.0f %.0f %.0f", ladder_floor(250000), ladder_floor(297300), ladder_floor(1e6), ladder_floor(10));
    // A renderer alone at 1280x720 (about 1.08 M drawn pixels) whose fit is
    // 609 k of work (406 k samples at stride 2): a stride-2 budget would draw 540 k samples, so it stays on
    // stride 4 (the 720p row of round 8's first run sat on stride 2 at 31 ms).
    double px720 = 1.08e6;
    CHECK(trace_work(local_budget(609000, px720), px720) <= 609000 && stride_for(local_budget(609000, px720) / px720) == 4,
          "a stride's share is not chosen over the fit (budget %.0f)", local_budget(609000, px720));
    CHECK(local_budget(5e6, 50000) == ladder_floor(5e6), "at many samples per pixel the ladder rung stands");
    // The cost model: 50,000 drawn pixels, a fixed 4 ms, the fast path 40 ns
    // per sample. Slot 33.3 ms, target 23.3 ms: 19.3 ms of samples.
    CostModel m;
    m.hq_prior = 2.0;
    m.observe(false, 250000, 10.0, 14.0);  // 250 k samples in 10 ms
    double fslot = 1000.0 / 30;
    // the high-quality path at 80 ns per sample (the prior) needs 400 k = 8 spp
    // for 32 ms: unaffordable, so the fit stays just under 8 spp on the fast path
    double f1 = m.fit_now(50000, 8, fslot);
    CHECK(f1 < 8 * 50000 && f1 > 7.9 * 50000, "fast path capped under the high-quality threshold (%.0f)", f1);
    // measured: the high-quality path costs 30 ns per sample here, so 19.3 ms buys 644 k
    m.observe(true, 500000, 15.0, 19.0);
    double f2 = m.fit_now(50000, 8, fslot);
    CHECK(std::fabs(f2 - (0.7 * fslot - 4.0) / 3e-5) < 1000, "high-quality fit from its own cost (%.0f)", f2);
    // and the frame it predicts lands at 70% of the slot
    CHECK(std::fabs(4.0 + f2 * 3e-5 - 0.7 * fslot) < 0.05, "predicted frame at the target");
  }
  {
    // The fit a renderer reports is a budget whose samples it can draw. Staging,
    // 2026-11-04 (direct streams, budget 250,000): a 432-line tile of 550,896
    // drawn pixels drew a stride-2 checkerboard (275,448 samples, render 12.5 ms,
    // trace 10.4 ms) and fitted 359,222 samples. Reported as a budget of 359,222,
    // the grid controller's next raise (the rung under fit / 1.15, 297,302) put
    // every pixel at one sample, 550,896 samples, 1.53 times the fit.
    {
      const double px = 550896, fit = 359222 * stride_cost(2);  // its samples were drawn at stride 2
      double rep = reported_fit(fit, px);
      double up = ladder_floor(rep / 1.15);
      CHECK(trace_work(up, px) <= fit && trace_work(rep, px) <= fit,
            "a reported fit never leads to a budget costing more than the fit (reported %.0f, raise to %.0f costs %.0f of %.0f)",
            rep, up, trace_work(up, px), fit);
      CHECK(samples_for(rep, px) == px / 2, "and it keeps the stride the tile affords (%.0f)", samples_for(rep, px));
      // a tile that affords every pixel reports up to the edge of one sample a pixel
      double rich = reported_fit(1.2 * px, px);
      CHECK(samples_for(rich, px) == px && rich > 1.4 * px, "a tile fitting 1.2 px reports %.0f (draws %.0f)", rich,
            samples_for(rich, px));
      // and every budget under a reported fit draws no more than the fit
      bool under = true;
      for (double f = 0.1 * px; f < 70 * px; f *= 1.07) {
        double r = reported_fit(f, px);
        for (double b = 0.05 * px; b <= r; b *= 1.05) under = under && trace_work(b, px) <= std::max(f, px / 4 * 2.0);
      }
      // A tile whose whole pixels take 1 ms per 0.02 px keeps to its slot whichever stride it goes to,
      // with the cost of a stride as measured (README, round 22).
      for (double f = 0.5 * px; f < 1.1 * px; f *= 1.03) {
        double r = reported_fit(f, px), measured = stride_for(r / px) == 4 ? 0.51 * px : stride_for(r / px) == 2 ? 0.76 * px : px;
        under = under && measured <= 1.03 * f;
      }
      CHECK(under, "no budget at or under a reported fit costs more than the fit");
    }
    // A drawn-size change keeps the cost model (and so the fit) and scales its
    // fixed part: started again, a tile moved by its height guard between 270 and
    // 540 reported no fit for 60 s at a time (staging, 2026-11-04: two of 14 tiles
    // at 0), and the grid controller does not raise while any tile has none.
    {
      CostModel m;
      for (int f = 0; f < 30 * 90; f++) m.observe(false, 275448, 10.4, 12.5, f / 30.0);
      double before = m.fit(550896, HQ_SPP, 1000.0 / 30, 90.0);
      m.rescale(4.0);
      double after = m.fit(550896 * 4, HQ_SPP, 1000.0 / 30, 90.0);
      CHECK(before > 0 && after > 0 && after < before, "the fit stays known across a size change (%.0f, then %.0f)", before,
            after);
      // a whole-image renderer alone picks its rung from the fit in samples (Codex
      // on #1515: given the reported budget, 1,000,000 pixels fitting 600,000
      // samples took 297,302, a quarter-sample stride-2 frame, not 420,448)
      CHECK(own_budget(800000, 0, 1e6) == 420448, "a whole-image renderer fitting 800,000 samples of work on 1,000,000 pixels takes 420,448 (%.0f)",
            own_budget(800000, 0, 1e6));
      bool own_raw = false;
      for (auto& l : source_lines("../src/pipeline.cpp"))
        own_raw = own_raw || l.find("own_budget(fit_work, fit_now_work, px)") != std::string::npos;
      CHECK(own_raw, "the pipeline gives a whole-image renderer's rung the fits in trace_work");
      bool reset = false;
      for (auto& l : source_lines("../src/pipeline.cpp")) reset = reset || l.find("cost_ = CostModel()") != std::string::npos;
      CHECK(!reset, "the pipeline keeps its cost model when the drawn size changes");
    }
    // The checkerboard's threads (checker.h): each drawn pixel of a region has
    // exactly one thread and no other pixel has one, for every stride, slot,
    // region origin parity and odd or even size.
    for (int half : {1, 2, 4})
      for (int parity = 0; parity < 4; parity++)
        for (int ex0 : {0, 1, 6, 7})
          for (int ey0 : {0, 1, 4, 9})
            for (int ew : {1, 5, 8})
              for (int eh : {1, 4, 7}) {
                std::vector<int> hits(ew * eh, 0);
                int tw = checker_threads_w(ew, half), th = checker_threads_h(eh, half);
                for (int tj = 0; tj < th + 1; tj++)
                  for (int ti = 0; ti < tw + 1; ti++) {
                    int i, j;
                    if (!checker_pixel(ti, tj, ex0, ey0, ew, eh, half, parity, &i, &j)) continue;
                    if (i >= 0 && j >= 0 && i < ew && j < eh) hits[j * ew + i]++;
                    else hits[0] += 100;  // a thread outside the region
                  }
                bool ok = true;
                for (int j = 0; j < eh; j++)
                  for (int i = 0; i < ew; i++)
                    ok = ok && hits[j * ew + i] == (checker_draws(ex0 + i, ey0 + j, half, parity) ? 1 : 0);
                if (!ok) {
                  CHECK(false, "checker threads: half %d parity %d origin %d,%d size %dx%d", half, parity, ex0, ey0, ew, eh);
                  goto checker_done;
                }
              }
    CHECK(true, "every drawn checkerboard pixel has exactly one thread");
  checker_done:;
    // The height a tile draws (HeightGuard). Staging, 2026-10-27: one viewer
    // opened a 16:9 terrain tile, which asked its renderer for 720 against the
    // wall's 432. Its frames took 36 ms (render 29 ms and two encodes) at the
    // lowest budget, so it drew every other slot and the wall, held to one
    // scene time, drew at 15 to 19 fps. A frame here costs 33 ns per drawn
    // pixel (14.5 ms at 432, the same tile's wall frames); a sky tile 16 ns.
    const double fslot = 1000.0 / 30;
    Rect r16{0.25, 0.5, 0.25, 0.25};
    auto px = [&](int h) {  // Renderer::drawn_pixels with the 16 px stream overlap
      Tile t = tile_geometry(r16, 16.0 / 9, h);
      int g = (int)std::ceil(GUARD_FRAC * t.full_h) + 2 + DENOISE_R + 16;
      return (double)(t.w + 2 * g) * (t.h + 2 * g);
    };
    // At the lowest budget a frame draws a stride-4 checkerboard with one
    // sample, so its samples are a quarter of its drawn pixels whatever the height.
    auto floor_samples = [&](int h) { return px(h) / 4; };
    // run the frame clock for `secs`: each frame takes ns_px * drawn pixels
    // (nine tenths of it the trace), and a frame longer than a slot skips the
    // slots it overran
    struct Run { long long frames = 0, skipped = 0, skipped_late = 0; int last_h = 0; };
    auto run = [&](HeightGuard& g, std::vector<int> asked, double ns_px, double t0, double secs) {
      Run o;
      double t = t0;
      while (t < t0 + secs) {
        int h = g.choose(asked, px, floor_samples, t);
        double ms = ns_px * 1e-6 * px(h);
        long long slots = std::max(1LL, (long long)std::ceil(ms / fslot - 1e-9));
        g.observe(t, h, {ms, 0.9 * ms, 0, floor_samples(h)});
        o.frames++;
        o.skipped += slots - 1;
        if (t >= t0 + 1.5) o.skipped_late += slots - 1;
        o.last_h = h;
        t += slots * fslot / 1000.0;
      }
      return o;
    };
    // the terrain tile: drawn at the wall's height for a minute, then a viewer opens it
    HeightGuard g;
    Run wall = run(g, {432}, 33.0, 0, 60);
    CHECK(wall.skipped == 0 && wall.last_h == 432, "the wall tile alone draws every slot (%lld skipped)", wall.skipped);
    Run open = run(g, {432, 720}, 33.0, 60, 60);
    CHECK(open.skipped_late == 0, "an opened terrain tile keeps every wall slot (%lld of %lld skipped after 1.5 s)",
          open.skipped_late, open.frames + open.skipped);
    CHECK(open.last_h == 432, "it draws at the wall's height and scales the opened stream up (drew %d)", open.last_h);
    // a fresh renderer asked for both at once tries the taller and steps down within 1.5 s
    HeightGuard f;
    Run fresh = run(f, {432, 720}, 33.0, 0, 30);
    CHECK(fresh.skipped <= 30 && fresh.skipped_late == 0 && fresh.last_h == 432,
          "a fresh terrain tile steps down within 1.5 s (%lld skipped, %lld after 1.5 s, drew %d)", fresh.skipped,
          fresh.skipped_late, fresh.last_h);
    // and does not try 720 again while the view stays as costly
    Run later = run(f, {432, 720}, 33.0, 30, 120);
    CHECK(later.skipped == 0 && later.last_h == 432, "no retry while 720 is predicted over its slot (%lld skipped)",
          later.skipped);
    // a sky tile affords 720: it draws the opened stream at its own height
    HeightGuard s;
    run(s, {432}, 16.0, 0, 30);
    Run sky = run(s, {432, 720}, 16.0, 30, 30);
    CHECK(sky.last_h == 720 && sky.skipped == 0, "a sky tile draws 720 (drew %d, %lld skipped)", sky.last_h, sky.skipped);
    // a view that turns costly while drawing 720 steps down; once cheap again, 720 comes back after the backoff
    Run turn = run(s, {432, 720}, 33.0, 60, 20);
    CHECK(turn.last_h == 432 && turn.skipped_late == 0, "costly view: back to 432 (drew %d, %lld skipped after 1.5 s)",
          turn.last_h, turn.skipped_late);
    Run cheap = run(s, {432, 720}, 16.0, 80, 30);
    CHECK(cheap.last_h == 432, "720 is not drawn again within the backoff (drew %d)", cheap.last_h);
    Run back = run(s, {432, 720}, 16.0, 110, 60);
    CHECK(back.last_h == 720 && back.skipped == 0, "after the backoff it is (drew %d)", back.last_h);
    // a tile too slow to draw min_frames frames in the 2 s window still steps down
    // (Codex on #1380: 432 and 2160 asked, 2160 at about 3 fps)
    HeightGuard crawl;
    Run c = run(crawl, {432, 2160}, 33.0, 0, 6);
    Run c2 = run(crawl, {432, 2160}, 33.0, 6, 20);
    CHECK(c.last_h == 432 && c2.skipped == 0 && c2.last_h == 432,
          "a 3 fps tile steps down (drew %d, then %lld skipped)", c2.last_h, c2.skipped);
    // a renderer at another frame rate judges frames against its own slot
    // (Codex on #1380: at FPS=60 a 20 ms 720 frame overruns every slot)
    HeightGuard sixty;
    sixty.slot_ms = 1000.0 / 60;
    double t60 = 0;
    for (int i = 0; i < 200; i++, t60 += 1.0 / 30) {  // 20 ms at 720 skips every other 60 fps slot
      int h = sixty.choose({432, 720}, px, floor_samples, t60);
      double ms = h == 720 ? 20.0 : 20.0 * px(432) / px(720);
      sixty.observe(t60, h, {ms, 0.9 * ms, 0, floor_samples(h)});
    }
    CHECK(sixty.drawn() == 432, "a 60 fps renderer leaves a 20 ms height (drew %d)", sixty.drawn());
    {
      bool set = false;
      for (auto& l : source_lines("../src/pipeline.cpp"))
        set = set || l.find("height_guard_.slot_ms = 1000.0 / o.fps;") != std::string::npos;
      CHECK(set, "the pipeline gives the height guard its own frame slot");
    }
    // a single asked height is drawn however slow (nothing lower to go to)
    HeightGuard one;
    Run solo = run(one, {720}, 33.0, 0, 5);
    CHECK(solo.last_h == 720, "one height asked: drawn (%d)", solo.last_h);
    // and nothing asked is 0
    CHECK(one.choose({}, px, floor_samples, 10) == 0, "nothing asked");
    // Staging, 2026-11-03: the broadcast's aggregator asks every tile for 180
    // and a viewer asks 432, at the grid budget of 176,777. A frame here costs
    // 45 ns per sample traced, 2.7 us per 1,000 drawn pixels for the rest of the
    // render and 1.5 ms of encodes (a T4 at full clocks, a terrain tile: 6.2 ms
    // render, 5.9 ms trace at 180). At 180 the budget draws 2 samples a pixel, at
    // 432 a stride-2 checkerboard: about the same samples, each half as costly
    // again. Predicted from the drawn pixels alone, 432 looked 4.4 times as
    // costly and the tile stayed at 180.
    {
      const double budget = 176777;
      auto work = [&](int h) { return trace_work(budget, px(h)); };
      auto cost = [&](int h) {
        HeightGuard::Cost c;
        c.work = work(h);
        c.trace_ms = 45e-6 * c.work;
        c.render_ms = c.trace_ms + 2.7e-6 * px(h);
        c.enc_ms = 1.5;
        return c;
      };
      HeightGuard both;
      long long skipped = 0;
      int last = 0;
      double t = 0;
      for (int pass = 0; pass < 2; pass++) {
        // the aggregator first, alone for 20 s; then the viewer as well
        std::vector<int> asked = pass == 0 ? std::vector<int>{180} : std::vector<int>{180, 432};
        for (double end = t + (pass == 0 ? 20 : 30); t < end;) {
          int h = both.choose(asked, px, work, t);
          HeightGuard::Cost c = cost(h);
          long long slots = std::max(1LL, (long long)std::ceil(c.frame_ms() / fslot - 1e-9));
          both.observe(t, h, c);
          if (pass == 1) skipped += slots - 1;
          last = h;
          t += slots * fslot / 1000.0;
        }
      }
      CHECK(last == 432 && skipped == 0, "a tile asked 180 and 432 at one budget draws 432 (drew %d, %lld skipped; %.1f ms at 432)",
            last, skipped, cost(432).frame_ms());
      // On ground where 432 really takes 30 ms a frame it is never tried: its samples cost more
      // than the ones measured at 180.
      HeightGuard dear;
      auto units = [&](int h) { return samples_for(budget, px(h)) * (h == 432 ? 1.5 : 1.0); };  // measured: stride 2 costs half as much again
      const double ns = (30 - 1.5 - 2.7e-6 * px(432)) / units(432);
      int tried = 0;
      for (int k = 0; k < 900; k++) {
        double now = k * fslot / 1000.0;
        std::vector<int> asked = k < 300 ? std::vector<int>{180} : std::vector<int>{180, 432};
        int h = dear.choose(asked, px, work, now);
        tried += h == 432;
        HeightGuard::Cost c;
        c.work = work(h);
        c.trace_ms = ns * units(h);
        c.render_ms = c.trace_ms + 2.7e-6 * px(h);
        c.enc_ms = 1.5;
        dear.observe(now, h, c);
      }
      CHECK(tried == 0, "432 lines at 30 ms a frame drawn %d times on a prediction from 180", tried);
      // and a budget at which 432 really costs more than the slot affords keeps
      // 180: one sample on every pixel at 432 (4 a pixel at 180)
      const double big = px(432);
      auto work2 = [&](int h) { return trace_work(big, px(h)); };
      HeightGuard heavy;
      int last2 = 0;
      double t2 = 0;
      for (int pass = 0; pass < 2; pass++) {
        std::vector<int> asked = pass == 0 ? std::vector<int>{180} : std::vector<int>{180, 432};
        for (double end = t2 + 20; t2 < end;) {
          int h = heavy.choose(asked, px, work2, t2);
          HeightGuard::Cost c;
          c.work = work2(h);
          c.trace_ms = 45e-6 * c.work;
          c.render_ms = c.trace_ms + 2.7e-6 * px(h);
          c.enc_ms = 1.5;
          heavy.observe(t2, h, c);
          last2 = h;
          t2 += std::max(1.0, std::ceil(c.frame_ms() / fslot - 1e-9)) * fslot / 1000.0;
        }
      }
      CHECK(last2 == 180, "at a budget of 1 sample a pixel at 432 (%.1f ms there) the tile keeps 180 (drew %d)",
            45e-6 * trace_work(big, px(432)) + 2.7e-6 * px(432) + 1.5, last2);
    }
  }
  {
    // The windowed fit: a camera path whose cost per sample swings 2x every
    // 20 s (40 ns on easy views, 80 ns on hard ones) at 30 fps. The latest
    // frames' fit swings 2x with it; the window's holds at the hard views.
    CostModel w;
    const double fslot = 1000.0 / 30, px = 50000;
    double lo_now = 1e18, hi_now = 0, lo_w = 1e18, hi_w = 0, first_w = -1, early = 0;
    for (int f = 0; f < 30 * 300; f++) {
      double t = f / 30.0;
      double c = (int(t / 20) % 2) ? 8e-5 : 4e-5;
      w.observe(false, 200000, 200000 * c, 200000 * c + 4.0, t);
      double fn = w.fit_now(px, 8, fslot), fw = w.fit(px, 8, fslot, t);
      if (t < 59.9) early = std::max(early, fw);
      if (fw > 0 && first_w < 0) first_w = t;
      if (t >= 120) {
        lo_now = std::min(lo_now, fn); hi_now = std::max(hi_now, fn);
        lo_w = std::min(lo_w, fw); hi_w = std::max(hi_w, fw);
      }
    }
    CHECK(early == 0 && first_w >= 59.9 && first_w < 62, "the windowed fit is known from 60 s (%.1f)", first_w);
    CHECK(hi_now / lo_now > 1.8, "the latest frames' fit swings with the path (%.0f to %.0f)", lo_now, hi_now);
    CHECK(hi_w / lo_w < 1.01, "the window's fit holds (%.0f to %.0f)", lo_w, hi_w);
    CHECK(std::fabs(lo_w - (0.7 * fslot - 4.0) / 8e-5) < 2000, "at the hard views' cost (%.0f)", lo_w);
  }
  {
    // Layout generations: the coordinator's scene body (fleet/PROTOCOL.md on
    // fleet-control: "layout_generation", "rect_from_frame", "previous_rect").
    std::string b = R"({"epoch_unix_ms": 1, "rect": {"x": 0.25, "y": 0, "w": 0.25, "h": 1}, "image_aspect": 1.7778,
        "camera": [{"t": 0, "pos": [0,1,0], "look": [0,1,10], "fov_deg": 60}], "time_of_day": 0.3,
        "layout_generation": 2, "rect_from_frame": 900, "previous_rect": {"x": 0.5, "y": 0, "w": 0.5, "h": 0.5}})";
    Scene sc = parse_scene(b);
    CHECK(sc.layout_generation == 2 && sc.rect_from_frame == 900 && sc.has_previous_rect && sc.previous_rect.x == 0.5 &&
              sc.previous_rect.h == 0.5 && sc.rect.x == 0.25,
          "layout fields parsed");
    std::string n = R"({"epoch_unix_ms": 1, "rect": {"x": 0, "y": 0, "w": 1, "h": 1}, "image_aspect": 1.7778,
        "camera": [{"t": 0, "pos": [0,1,0], "look": [0,1,10], "fov_deg": 60}], "time_of_day": 0.3,
        "layout_generation": 3, "rect_from_frame": null, "previous_rect": null})";
    Scene sn = parse_scene(n);
    CHECK(sn.layout_generation == 3 && sn.rect_from_frame == -1 && !sn.has_previous_rect, "null layout fields");
    bool threw = false;
    try {
      parse_scene(R"({"epoch_unix_ms": 1, "rect": {"x": 0, "y": 0, "w": 1, "h": 1}, "image_aspect": 1.7778,
        "camera": [{"t": 0, "pos": [0,1,0], "look": [0,1,10], "fov_deg": 60}], "time_of_day": 0.3,
        "previous_rect": {"x": 0, "y": 0, "w": 1, "h": 1}})");
    } catch (const std::exception&) { threw = true; }
    CHECK(threw, "previous_rect without rect_from_frame is refused");
    // a stream keeps its whole image's height across a re-tile: 2x2 -> 4x1
    Rect a{0, 0, 0.5, 0.5}, c{0, 0, 0.25, 1};
    int full = tile_geometry(a, 16.0 / 9, 270).full_h;
    int h2 = tile_h_for(c, 16.0 / 9, full);
    CHECK(full == 540 && h2 == 540 && tile_geometry(c, 16.0 / 9, h2).full_h == 540, "540 -> tile height %d", h2);
    // a budget posted with a t in the past applies from the next slot
    BudgetSchedule bs;
    double bb;
    bs.add((long long)std::ceil(0.0 * 30), 707107);
    CHECK(bs.at(26000, &bb) && bb == 707107, "a past t applies at once");
    // a scene on the same clock keeps the schedule; on a new clock the budget
    // in force carries over from slot 0; a scene with its own budget clears it
    BudgetSchedule s2;
    s2.add(100, 500000);
    s2.add(400, 353553);
    BudgetSchedule same = schedule_after_scene(s2, true, false, 200);
    CHECK(same.at(200, &bb) && bb == 500000 && same.at(400, &bb) && bb == 353553, "same clock keeps the entries");
    BudgetSchedule fresh = schedule_after_scene(s2, false, false, 200);
    CHECK(fresh.at(0, &bb) && bb == 500000 && fresh.at(400, &bb) && bb == 500000, "new clock carries the budget in force");
    BudgetSchedule none = schedule_after_scene(s2, false, false, 50);
    CHECK(none.size() == 0, "nothing in force, nothing carried");
    CHECK(schedule_after_scene(s2, true, true, 200).size() == 0, "a scene budget clears the schedule");
  }
  // --- text styles (words[].text_style)
  {
    auto scene_with = [](const std::string& word) {
      return parse_scene(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
        "camera":[{"t":0,"pos":[-15,2.2,-100],"look":[-70,1.4,-70],"fov_deg":62}],"time_of_day":0.245,"words":[)" + word +
                         "]}");
    };
    CHECK(scene_with(R"({"text":"AVA hi","t":1})").words[0].style == TEXT_STYLE_LOCKUP, "text_style absent: lockup");
    CHECK(scene_with(R"({"text":"a","t":1,"text_style":"skywriting"})").words[0].style == TEXT_STYLE_SKYWRITING &&
              scene_with(R"({"text":"a","t":1,"text_style":"landmark"})").words[0].style == TEXT_STYLE_LANDMARK &&
              scene_with(R"({"text":"a","t":1,"text_style":"lockup"})").words[0].style == TEXT_STYLE_LOCKUP &&
              scene_with(R"({"text":"a","t":1,"text_style":null})").words[0].style == TEXT_STYLE_LOCKUP,
          "text_style names");
    bool threw = false;
    try { scene_with(R"({"text":"a","t":1,"text_style":"classic"})"); } catch (const std::exception&) { threw = true; }
    CHECK(threw, "an unknown text_style (classic is gone) is refused");
    Tile tl = tile_geometry(Rect{0, 0, 1, 1}, 16.0 / 9, 540);
    uint64_t key;
    bool held;
    FrameParams pl = build_frame(scene_with(R"({"text":"AVA hi","t":1})"), tl, 2.0, &key, &held);
    CHECK(pl.n_text == 2 && pl.text[0].style == GTEXT_TYPE && pl.text[1].style == GTEXT_TYPE &&
              memcmp(pl.text[1].ch, "AVA hi", 6) == 0,
          "lockup: the clock and the word as type, case kept");
    CHECK(pl.text[0].occlude == 0 && pl.text[1].occlude == 1, "nothing hides the clock; terrain hides the word");
    // kerning: V tucks under A, so V starts before A's advance ends
    CHECK(pl.text[1].gx[1] < pl.text[1].gx[0] + 0.69f - 0.02f, "A V kerned (V at %.3f em)", pl.text[1].gx[1]);
    // the clock's digits sit on one advance: its width does not change as it counts
    FrameParams p2 = build_frame(scene_with(R"({"text":"AVA hi","t":1})"), tl, 3.0, &key, &held);
    CHECK(fabsf(pl.text[0].width - p2.text[0].width) < 1e-6f && pl.text[0].width > 3.0f,
          "the clock's width does not change as it counts (%.4f, %.4f)", pl.text[0].width, p2.text[0].width);
    // the message sits above the clock, both from one left edge
    auto screen = [](const FrameParams& f, const GText& g, float* u, float* v) {
      V3 d = g.center - f.cam.pos;
      *u = dot(d, f.cam.right) / dot(d, f.cam.fwd);
      *v = dot(d, f.cam.up) / dot(d, f.cam.fwd);
    };
    float um, vm, uc, vc;
    screen(pl, pl.text[1], &um, &vm);
    screen(pl, pl.text[0], &uc, &vc);
    CHECK(fabsf(um - uc) < 1e-4f && vm > vc && um < 0, "left-aligned lockup, message above the clock (u %.4f %.4f, v %.4f %.4f)",
          um, uc, vm, vc);
    // the clock keeps its place whatever the word's style, or with no word
    FrameParams ps = build_frame(scene_with(R"({"text":"Hello","t":1,"text_style":"skywriting"})"), tl, 2.0, &key, &held);
    FrameParams pk = build_frame(scene_with(R"({"text":"Hello","t":1,"text_style":"landmark"})"), tl, 2.0, &key, &held);
    FrameParams pn = build_frame(scene_with(R"({"text":"Hello","t":100})"), tl, 2.0, &key, &held);
    float u2, v2_, u3, v3_, u4, v4_;
    screen(ps, ps.text[0], &u2, &v2_);
    screen(pk, pk.text[0], &u3, &v3_);
    screen(pn, pn.text[0], &u4, &v4_);
    CHECK(pn.n_text == 1 && fabsf(u2 - uc) < 1e-5f && fabsf(u3 - uc) < 1e-5f && fabsf(u4 - uc) < 1e-5f &&
              fabsf(v2_ - vc) < 1e-5f && fabsf(v3_ - vc) < 1e-5f && fabsf(v4_ - vc) < 1e-5f,
          "the clock does not move with the word's style");
    CHECK(ps.text[1].style == GTEXT_SMOKE && pk.text[1].style == GTEXT_LANDMARK, "each word in its own style");
    // skywriting stays up about 25 s after the last letter, then fades
    FrameParams ps1 = build_frame(scene_with(R"({"text":"Hello","t":1,"text_style":"skywriting"})"), tl, 26.0, &key, &held);
    FrameParams ps2 = build_frame(scene_with(R"({"text":"Hello","t":1,"text_style":"skywriting"})"), tl, 50.0, &key, &held);
    CHECK(ps1.text[1].alpha == 1.0f && ps2.text[1].alpha == 0.0f, "skywriting: up at 25 s, gone at 49 s (%.2f, %.2f)",
          ps1.text[1].alpha, ps2.text[1].alpha);
    // landmark letters stand on the ground under their middles, facing where the camera was
    const GText& lg = pk.text[1];
    V3 nz = cross(lg.right, lg.up);
    float dcam = length(lg.center - pk.cam.pos);
    CHECK(dot(nz, pk.cam.pos - lg.center) > 0 && dcam > 2.0f && dcam < 15.0f, "landmark faces the camera, %.2f km out", dcam);
    int on = 0;
    for (int k = 0; k < lg.len; k++) {
      if (lg.ch[k] == ' ') continue;
      V3 base = lg.center + lg.right * ((lg.gx[k] + 0.25f) * lg.height) + lg.up * (lg.gy[k] * lg.height);
      double bp[3] = {base.x, base.y, base.z};
      double ground = std::max(0.0, (double)surface_h(v2(base.x, base.z), 9, host_noise().tab.data())) -
                      (bp[0] * bp[0] + bp[2] * bp[2]) / (2.0 * PLANET_R);
      on += fabs(base.y - ground) < 0.25 * lg.height;
    }
    CHECK(on >= lg.len - 1, "landmark letters stand on the ground (%d of %d)", on, lg.len);
    // a landmark word starts a new hold (its letters shade the terrain)
    uint64_t k1, k2;
    build_frame(scene_with(R"({"text":"Hello","t":100,"text_style":"landmark"})"), tl, 50.0, &k1, &held);
    build_frame(scene_with(R"({"text":"Hello","t":1,"text_style":"landmark"})"), tl, 50.0, &k2, &held);
    CHECK(held && k1 != k2, "a landmark word changes the hold key");
    // a landmark that appears on a frame slot inside a hold shades the terrain
    // the same way on every frame of that hold: tiles that start rendering at
    // the appearance frame and one frame later must accumulate the same samples
    {
      Scene sw = scene_with(R"({"text":"Hello","t":50,"text_style":"landmark"})");
      uint64_t ka, kb;
      bool ha, hb;
      FrameParams fa = build_frame(sw, tl, 50.0, &ka, &ha);
      FrameParams fb = build_frame(sw, tl, 50.0 + 1.0 / 30.0, &kb, &hb);
      int sa = 0, sb = 0;
      for (int i = 0; i < fa.n_text; i++) sa += casts_landmark_shadow(fa.text[i]);
      for (int i = 0; i < fb.n_text; i++) sb += casts_landmark_shadow(fb.text[i]);
      CHECK(ha && hb && ka == kb && sa == 1 && sb == 1,
            "a landmark appearing inside a hold casts its shadow from the hold's first frame (held %d %d, same key %d, shadows %d %d)",
            ha, hb, ka == kb, sa, sb);
    }
  }
  // --- review round: tile width, re-tile height, layout switch, words, wrapped lockup, pipeline locking
  {
    // a rect too wide to encode at the requested height keeps the whole rect
    Rect half_high{0, 0, 1, 0.5};
    Tile t = tile_geometry(half_high, 16.0 / 9, 2160);
    CHECK(t.w <= 4096 && std::abs(t.w - half_high.w * t.full_w) <= 1 && t.h == (int)std::lround(half_high.h * t.full_h),
          "a wide tile covers its rect (w %d of full %d, h %d of full %d)", t.w, t.full_w, t.h, t.full_h);
    Tile two = tile_geometry(Rect{0.5, 0, 0.5, 0.5}, 16.0 / 9, 2160);
    CHECK(two.x0 <= t.w && two.x0 + two.w >= two.full_w - 1, "two wide tiles meet and reach the right edge (%d+%d of %d)",
          two.x0, two.w, two.full_w);
    // a whole image taller than any tile gets the tallest tile, not the shortest
    int hh = tile_h_for(Rect{0, 0, 0.25, 1}, 16.0 / 9, 2880);
    CHECK(hh == 2160, "re-tile to a full-height column from a 2880-high image: tile height %d", hh);
    // a scene without layout_generation replaces a pending switch and ends the generation
    Scene g2;
    g2.layout_generation = 2;
    g2.rect_from_frame = 300;
    g2.has_previous_rect = true;
    g2.previous_rect = Rect{0, 0, 0.5, 0.5};
    g2.rect = Rect{0, 0, 0.5, 1};
    LayoutSwitch ls;
    ls.on_scene(g2);
    CHECK(ls.pending && ls.next == 2 && ls.k == 300, "a new generation is pending");
    ls.on_scene(g2);
    CHECK(ls.pending && ls.k == 300, "the same generation re-posted changes nothing");
    Scene plain;
    ls.on_scene(plain);
    CHECK(!ls.pending && !ls.take(300) && ls.cur == -1, "a generationless scene cancels the pending switch");
    ls.on_scene(g2);
    CHECK(ls.take(300) && ls.cur == 2 && !ls.pending, "the switch takes effect at its frame");
    ls.on_scene(plain);
    CHECK(ls.cur == -1 && !ls.pending, "a generationless scene leaves no generation in force (header null)");
    // leaving a numbered layout must reach open streams: the header names the
    // generation, and with the geometry unchanged nothing else would resend it
    CHECK(ls.take_cleared(), "leaving a numbered layout is reported once");
    CHECK(!ls.take_cleared(), "the report is consumed");
    ls.on_scene(plain);
    CHECK(!ls.take_cleared(), "a generationless scene after a generationless one reports nothing");
    ls.on_scene(g2);
    ls.on_scene(plain);
    CHECK(!ls.take_cleared(), "cancelling a pending switch while no generation was in force reports nothing");
    {
      auto hdr_a = std::make_shared<const std::string>("generation 2");
      auto hdr_b = std::make_shared<const std::string>("generation null");
      Subscriber open;
      open.offer_header(8, hdr_a);
      open.need_key = false;
      open.offer_header(8, hdr_b);
      CHECK(open.q.size() == 1, "an open stream does not get the same encoder's header twice");
      open.restart_header();
      open.offer_header(8, hdr_b);
      CHECK(open.q.size() == 2 && *open.q.back().m == "generation null" && open.need_key,
            "a restarted stream gets the new header and waits for a keyframe");
    }
    // a word on screen is found behind words scheduled later
    std::string words = R"({"text":"early","t":1})";
    for (int i = 0; i < 16; i++) words += R"(,{"text":"later","t":)" + std::to_string(100 + i) + "}";
    Scene ws = parse_scene(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
        "camera":[{"t":0,"pos":[-15,2.2,-100],"look":[-70,1.4,-70],"fov_deg":60}],"time_of_day":0.245,"words":[)" + words + "]}");
    uint64_t key;
    bool held;
    Tile whole = tile_geometry(Rect{0, 0, 1, 1}, 16.0 / 9, 1080);
    FrameParams pw = build_frame(ws, whole, 10.0, &key, &held);
    CHECK(pw.n_text == 2 && memcmp(pw.text[1].ch, "early", 5) == 0, "the word at t=1 shows at t=10 behind 16 later ones");
    // a wrapped lockup message stays inside the image, its lines apart, above the clock
    Scene wl = parse_scene(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
        "camera":[{"t":0,"pos":[-15,2.2,-100],"look":[-70,1.4,-70],"fov_deg":60}],"time_of_day":0.245,
        "words":[{"text":"WELCOME TO THE AMAZING WORLD","t":1}]})");
    FrameParams pl = build_frame(wl, whole, 3.0, &key, &held);
    auto v_of = [&](const GText& g, float em_up) {
      V3 d = g.center + g.up * (em_up * g.height) - pl.cam.pos;
      return dot(d, pl.cam.up) / (dot(d, pl.cam.fwd) * pl.cam.tan_half);
    };
    CHECK(pl.n_text == 3, "clock and two lines (%d texts)", pl.n_text);
    if (pl.n_text == 3) {
      float top1 = v_of(pl.text[1], SDF_CAP_HEIGHT), base1 = v_of(pl.text[1], 0);
      float top2 = v_of(pl.text[2], SDF_CAP_HEIGHT), base2 = v_of(pl.text[2], 0);
      float clock_top = v_of(pl.text[0], SDF_CAP_HEIGHT);
      CHECK(top1 < 1.0f && top2 < 1.0f, "wrapped lockup inside the image (cap tops at v %.3f, %.3f)", top1, top2);
      CHECK(top2 < base1 && clock_top < base2, "lines apart and above the clock (%.3f < %.3f, %.3f < %.3f)", top2, base1,
            clock_top, base2);
    }
    // a lockup message wider than the image, with no space to wrap at or wrapped
    // into lines still too wide, ends inside the image
    auto right_u = [](const FrameParams& f, const GText& g) {
      V3 d = g.center + g.right * (g.width * g.height) - f.cam.pos;
      return dot(d, f.cam.right) / (dot(d, f.cam.fwd) * f.cam.tan_half * (16.0f / 9));
    };
    for (const char* text : {"WWWWWWWWWWWWWWWWWWWWWWWWWWWW",
                             "W WWWWWWWWWWWWWWWWWWWWWWWWWW"}) {
      Scene ww = parse_scene(std::string(R"({"epoch_unix_ms":0,"rect":{"x":0,"y":0,"w":1,"h":1},"image_aspect":1.7778,
          "camera":[{"t":0,"pos":[-15,2.2,-100],"look":[-70,1.4,-70],"fov_deg":60}],"time_of_day":0.245,
          "words":[{"text":")") + text + R"(","t":1}]})");
      FrameParams pw2 = build_frame(ww, whole, 3.0, &key, &held);
      float worst = -1e9f;
      for (int i = 1; i < pw2.n_text; i++) worst = std::max(worst, right_u(pw2, pw2.text[i]));
      CHECK(pw2.n_text >= 2 && worst < 1.0f, "a long lockup message ends inside the image (%zu chars, right edge u %.3f)",
            strlen(text), worst);
    }
    // the boot id: 32 hex digits, a new one per process, reported by /health
    {
      std::string a = new_boot_id(), b = new_boot_id();
      bool hex = a.size() == 32;
      for (char c : a) hex = hex && ((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f'));
      CHECK(hex, "a boot id is 32 lowercase hex digits: %s", a.c_str());
      CHECK(a != b, "two boot ids differ: %s %s", a.c_str(), b.c_str());
      bool reported = false, kept = false;
      for (auto& l : source_lines("../src/pipeline.cpp"))
        reported = reported || (l.find("\\\"boot_id\\\":") != std::string::npos && l.find("boot_id_") != std::string::npos);
      for (auto& l : source_lines("../src/pipeline.h"))
        kept = kept || l.find("const std::string boot_id_ = new_boot_id();") != std::string::npos;
      CHECK(kept && reported, "the pipeline makes one boot id at start (%d) and health_json reports it (%d)", kept, reported);
    }
    // pipeline.cpp: the fields health_json and fatal() read on server threads are
    // written under hmu_, and a failed encoder open gives its buffer back
    std::vector<std::string> src = source_lines("../src/pipeline.cpp");
    CHECK(src.size() > 100, "read src/pipeline.cpp (%zu lines)", src.size());
    int writes = 0, unguarded = 0;
    for (size_t i = 0; i < src.size(); i++) {
      for (const char* f : {"fatal_ =", "gpu_name_ =", "startup_ready_ms_ =", "first_frame_ms_ =", "first_sent_ms_ ="}) {
        if (src[i].find(f) == std::string::npos) continue;
        writes++;
        if (!under_hmu(src, i)) { unguarded++; fprintf(stderr, "  unguarded: pipeline.cpp:%zu: %s\n", i + 1, src[i].c_str()); }
      }
    }
    CHECK(writes >= 5 && unguarded == 0, "health fields written under hmu_ (%d writes, %d not)", writes, unguarded);
    bool fatal_read_locked = false, failed_retired = false;
    for (size_t i = 0; i < src.size(); i++) {
      if (src[i].find("return fatal_;") != std::string::npos) fatal_read_locked = under_hmu(src, i);
      if (src[i].find("if (ready.failed) {") != std::string::npos)
        for (size_t j = i + 1; j < src.size() && src[j].find("continue;") == std::string::npos; j++)
          failed_retired = failed_retired || src[j].find("retire(ready)") != std::string::npos;
    }
    CHECK(fatal_read_locked, "fatal() reads fatal_ under hmu_");
    CHECK(failed_retired, "a failed encoder open is retired (its NV12 buffer freed) before the stream is closed");
    // frame_once restarts every stream's header, under mu_, when a scene ended the numbered layout
    bool restarts = false, restart_locked = false, idr_forced = false;
    for (size_t i = 0; i < src.size(); i++) {
      if (src[i].find("lay_.take_cleared()") != std::string::npos) {
        restart_locked = src[i].find("if (") != std::string::npos;
        for (size_t j = i + 1; j < i + 4 && j < src.size(); j++) restarts = restarts || src[j].find("restart_header()") != std::string::npos;
      }
      if (src[i].find("generation_cleared) e.want_idr = true") != std::string::npos) idr_forced = true;
    }
    CHECK(restarts && restart_locked, "frame_once restarts the headers of open streams when the numbered layout ended");
    CHECK(idr_forced, "the encoders force a keyframe for the restarted headers");
  }
  // --- a connection the system has no thread for is refused, not fatal
  {
    // a maker that refuses, as std::thread's constructor does at a pids limit
    ThreadMaker refuse = [](std::function<void()>) -> std::thread {
      throw std::system_error(std::make_error_code(std::errc::resource_unavailable_try_again));
    };
    bool ran = false;
    std::thread t;
    CHECK(!start_thread([&] { ran = true; }, &t, refuse) && !ran && !t.joinable(),
          "a refused joinable thread reports false and its function never runs");
    CHECK(!start_thread([&] { ran = true; }, nullptr, refuse) && !ran,
          "a refused detached thread reports false and its function never runs");
    std::atomic<int> runs{0};
    CHECK(start_thread([&] { runs++; }, &t) && t.joinable(), "a thread the system gives is started");
    t.join();
    CHECK(runs == 1, "its function ran once");
    // every per-connection thread in server.cpp goes through start_thread: the
    // accept loop's and the stream writer's, and no other thread is started per
    // connection
    std::vector<std::string> src = source_lines("../src/server.cpp");
    // a thread constructed in place: std::thread(...) or std::thread name(...) / {...};
    // serve()'s TLS accept loop, started once at startup, is the one allowed
    const std::regex constructed(R"(std::thread(\s+\w+)?\s*[({])");
    int starts = 0, raw = 0;
    for (auto& l : src) {
      if (l.find("start_thread(") != std::string::npos) starts++;
      if (std::regex_search(l, constructed) && l.find("accept_loop(tfd_, true)") == std::string::npos) raw++;
    }
    CHECK(starts == 2 && raw == 0, "server.cpp starts its per-connection threads with start_thread (%d) and no other way (%d)",
          starts, raw);
  }
  // --- #1478: a viewer whose writer stalls for 2 s gets no frame older than
  // 200 ms afterwards. A live view must not replay seconds-old frames: the
  // queue is dropped to the next keyframe and the stream resumes live.
  {
    double now = 0;  // ms
    Subscriber s;
    s.now = [&] { return now; };
    auto frame = [&](bool key) { return std::make_shared<const std::string>((key ? "K" : "f") + std::to_string((long long)now)); };
    bool want_idr = true;
    s.offer_header(720, std::make_shared<const std::string>("hdr"));
    double worst = 0;
    int delivered = 0;
    auto drain = [&] {
      while (auto m = s.try_pop()) {
        if ((*m)[0] != 'f' && (*m)[0] != 'K') continue;
        double age = now - std::stod(m->substr(1));
        worst = std::max(worst, age);
        delivered++;
      }
    };
    // 30 fps; the writer stalls from 100 ms to 2100 ms, then keeps up
    for (int i = 0; now < 3000; i++, now = i * (1000.0 / 30)) {
      bool key = want_idr || i % 60 == 0;
      want_idr = false;
      s.offer_header(720, std::make_shared<const std::string>("hdr"));
      if (s.offer_frame(frame(key), key) == Subscriber::DROPPED) want_idr = true;
      if (now < 100 || now >= 2100) drain();
    }
    CHECK(delivered > 20, "the stream resumed after the stall (%d frames delivered)", delivered);
    // the bound the live view needs, independent of the queue's constant
    const double live_ms = 200;
    CHECK(worst <= live_ms, "no frame reaches the viewer older than %.0f ms after a 2 s stall (oldest %.0f ms)", live_ms,
          worst);
  }
  // --- the writer drops frames that waited too long even when no new frame is
  // offered (a still picture): the render thread hears of it at its next offer,
  // asks for a keyframe, and the header goes out again before it
  {
    double now = 0;
    Subscriber s;
    s.now = [&] { return now; };
    auto msg = [](const char* m) { return std::make_shared<const std::string>(m); };
    s.offer_header(720, msg("hdr"));
    CHECK(s.offer_frame(msg("key"), true) == Subscriber::SENT, "the first keyframe is queued");
    s.offer_frame(msg("delta"), false);
    s.push(msg("pong"));
    now = 500;
    auto first = s.try_pop();
    CHECK(first && *first == "pong", "a control frame is kept, the stale frames and header are not (%s)", first ? first->c_str() : "none");
    CHECK(!s.try_pop(), "nothing else is left");
    std::string v = viewers_json({std::shared_ptr<Subscriber>(&s, [](Subscriber*) {})});
    CHECK(v.find("\"drops\":1") != std::string::npos, "/health counts the drop per viewer (%s)", v.c_str());
    s.offer_header(720, msg("hdr"));
    CHECK(s.offer_frame(msg("delta"), false) == Subscriber::DROPPED, "the next delta frame reports the drop, so the caller asks for a keyframe");
    CHECK(s.offer_frame(msg("key"), true) == Subscriber::SENT, "the keyframe goes out");
    auto h = s.try_pop();
    auto k = s.try_pop();
    CHECK(h && k && *h == "hdr" && *k == "key", "the header goes out again before the keyframe");
  }
  // --- a writer that drops the queue while a frame is being offered: the frame
  // is not queued on top of what was dropped (its references are gone), the
  // offer says DROPPED, and the caller asks for a keyframe (Codex, #1481)
  {
    double t = 0;
    bool writer_now = false;
    Subscriber s;
    s.now = [&] {
      if (writer_now) {  // the writer runs at this moment, inside the offer
        writer_now = false;
        s.try_pop();
      }
      return t;
    };
    auto msg = [](const char* m) { return std::make_shared<const std::string>(m); };
    s.offer_header(720, msg("hdr"));
    CHECK(s.offer_frame(msg("key"), true) == Subscriber::SENT, "the keyframe is queued");
    s.try_pop();
    s.try_pop();
    CHECK(s.offer_frame(msg("d1"), false) == Subscriber::SENT, "a delta frame is queued");
    t = 201;  // the writer stalled past the bound
    s.offer_header(720, msg("hdr"));
    writer_now = true;
    Subscriber::Offer o = s.offer_frame(msg("d2"), false);
    std::string left;
    while (auto m = s.try_pop()) left += *m + " ";
    CHECK(o == Subscriber::DROPPED && left.find("d2") == std::string::npos,
          "a delta offered while the writer drops the queue is not sent (offer %d, sent: %s)", (int)o, left.c_str());
  }
  // --- a slow subscriber whose queue is cleared still gets the stream header
  {
    auto msg = [](const char* m) { return std::make_shared<const std::string>(m); };
    Subscriber s;
    s.offer_header(1080, msg("hdr-1080"));
    CHECK(s.offer_frame(msg("key"), true) == Subscriber::SENT, "the first keyframe goes out");
    for (int i = 0; i <= SUB_MAX_QUEUED_MSGS; i++) s.push(msg("frame"), Subscriber::FRAME);  // the reader stalls
    s.offer_header(720, msg("hdr-720"));  // its height changes: a new header is queued
    CHECK(s.offer_frame(msg("key"), true) == Subscriber::DROPPED, "an overflowing queue is dropped");
    // the next frame: the header for the current key, then the recovery keyframe
    s.offer_header(720, msg("hdr-720"));
    CHECK(s.offer_frame(msg("key"), false) == Subscriber::SKIPPED, "a delta frame waits for the keyframe");
    CHECK(s.offer_frame(msg("key"), true) == Subscriber::SENT, "the recovery keyframe goes out");
    std::string order;
    for (auto& m : s.q) order += *m.m + " ";
    CHECK(s.q.size() == 2 && *s.q[0].m == "hdr-720" && *s.q[1].m == "key",
          "after a dropped queue the header is sent again before the keyframe (queue: %s)", order.c_str());
  }
  {
    // A camera that sees no land: find_ridge_cached answers false and still
    // writes at and dist, since its cache stores them with the miss.
    const double pos[3] = {0.0, 2.0, 0.0}, look[3] = {0.0, 50.0, 0.001};
    GCam sky = make_cam(pos, look, 60.0, 16.0 / 9.0);
    V3 at = v3(NAN, NAN, NAN);
    float dist = NAN;
    bool ok = find_ridge_cached(sky, 16.0f / 9.0f, 4.0f, 0.1f, &at, &dist);
    CHECK(!ok && dist == 0.0f && at.x == sky.pos.x && at.y == sky.pos.y && at.z == sky.pos.z,
          "a ridge search that finds no land still writes its outputs (ok %d, dist %g, at.y %g)", ok, dist, at.y);
  }
  // The quality reference holds the camera where the frame has it and draws
  // the clouds and water at the frame's layer time: moving and after the
  // demo loop wraps (t 136 is scene time 16), and inside a hold (scene time
  // 5 of the hold 0..10, whose layer time is its start).
  {
    Scene s = default_scene();
    Tile tl = tile_geometry(Rect{}, s.image_aspect, 270);
    for (double t : {16.0, 136.0, 125.0}) {
      uint64_t k1, k2;
      bool h1, h2;
      FrameParams a = build_frame(s, tl, t, &k1, &h1);
      FrameParams b = build_frame(held_reference(s, t), tl, t, &k2, &h2);
      CHECK(h2 && b.layer_t == a.layer_t && b.wind.x == a.wind.x && b.wave_t == a.wave_t &&
                std::fabs(b.cam.pos.x - a.cam.pos.x) < 1e-6f && std::fabs(b.cam.fwd.z - a.cam.fwd.z) < 1e-6f,
            "the held reference of t %g: held %d, layer_t %g against %g", t, (int)h2, b.layer_t, a.layer_t);
    }
  }
  tlscheck::run();
  {
    // A cloud in front of a word hides it, also where a ridge's edge crosses the pixel:
    // occ_vis (render.cu) must reject the pixel's own cloud before it probes the ground,
    // whose coverage knows nothing of clouds. (A GPU scene with a cloud exactly in front of
    // a word at a ridge's edge is not one the seam test can place; this pins the order.)
    bool in = false, cloud_first = false, probed = false;
    for (auto& l : source_lines("../src/render.cu")) {
      if (l.find("__device__ float occ_vis(") != std::string::npos) in = true;
      else if (in && l.rfind("}", 0) == 0) break;
      if (!in) continue;
      if (l.find("if (o.cloud && o.d[4] < t) return 0.0f;") != std::string::npos && !probed) cloud_first = true;
      if (l.find("march_terrain(") != std::string::npos) probed = true;
    }
    CHECK(in && probed && cloud_first, "occ_vis hides a word behind the pixel's own cloud before probing the ground");
    bool passed = false;
    for (auto& l : source_lines("../src/render.cu"))
      passed = passed || l.find("occ.cloud = cloud_bit(cur_g[") != std::string::npos;
    CHECK(passed, "k_finish gives occ_vis the pixel's cloud bit");
  }

  {
    // Every place that puts samples together joins the kinds they hit (denoise.h): the samples of
    // a frame and of a hold, a checkerboard's fill, the frames before, and the motion a hold
    // starts from.
    int n = 0;
    for (auto& l : source_lines("../src/render.cu"))
      for (const char* w : {"    kinds |= seen(hh.id, hh.cloud);", "all_kinds(aux.y) | seen(hh.id, hh.cloud)", "kinds |= nk[k];",
                            "hc_kinds |= all_kinds(a.y);", "kinds |= (int)hg.w;"})
        n += l.find(w) != std::string::npos;
    CHECK(n == 5, "%d of the 5 places join the kinds of their samples", n);
  }

  // The baked ground (relief.h): gullies' spurs, rock and trees stand above surface_h.
  {
    const V4* tab = host_noise().tab.data();
    Tile tl = tile_geometry(Rect{0, 0, 1, 1}, 16.0 / 9, 432);
    uint64_t k;
    bool held;
    auto top = [&](V2 q, int level) {
      Ground g = relief_at(q, relief_texel(level), tab);
      return fmaxf(g.h + g.canopy, g.water);
    };
    auto rise = [&](V2 q, int level) { return top(q, level) - surface_h(q, 9, tab); };
    // the highest rises: the best of a coarse sweep, each climbed from there
    float highest = 0, least = 1e9f;
    V2 where = v2(0, 0);
    std::vector<std::pair<float, V2>> best;
    for (int i = 0; i < 40000; i++) {
      V2 q = v2(-120 + 180 * relief_u(relief_hash(i, 1, 7u)), -120 + 180 * relief_u(relief_hash(i, 2, 7u)));
      best.push_back({rise(q, 3), q});
    }
    std::partial_sort(best.begin(), best.begin() + 40, best.end(), [](const auto& a, const auto& b) { return a.first > b.first; });
    best.resize(40);
    best.push_back({0, v2(-26.6731f, -62.2588f)});  // found by a longer search: 174 m
    for (auto& [r0, q] : best) {
      for (float step = 0.05f; step > 0.0005f; step *= 0.6f)
        for (int i = 0; i < 24; i++) {
          V2 n = q + v2(cosf(i * 0.2618f), sinf(i * 0.2618f)) * step;
          if (rise(n, 3) > rise(q, 3)) q = n;
        }
      for (int l = 0; l < 8; l++) highest = fmaxf(highest, rise(q, l));
      // the camera put on the ground there is lifted clear of all of it
      Scene s = default_scene();
      s.loop_s = 0;
      s.camera = {{0, {q.x, 0, q.y}, {q.x + 1, 0.2, q.y}, 50}};
      FrameParams p = build_frame(s, tl, 1.0, &k, &held);
      for (int l = 0; l < 8; l++)
        if (float c = alt_flat(p.cam.pos) - top(v2(p.cam.pos.x, p.cam.pos.z), l); c < least) { least = c; where = q; }
    }
    CHECK(highest > 0.15f && highest < RELIEF_RISE_KM, "the ground rises %.0f m above surface_h (RELIEF_RISE_KM allows %.0f)",
          1000 * highest, 1000 * RELIEF_RISE_KM);
    // nothing stands above the height the marches stop looking at
    float peak = 0;
    for (int i = 0; i < 20000; i++) {
      V2 q = v2(-400 + 800 * relief_u(relief_hash(i, 3, 7u)), -400 + 800 * relief_u(relief_hash(i, 4, 7u)));
      peak = fmaxf(peak, top(q, 6));
    }
    CHECK(peak < TERRAIN_MAX, "a summit at %.2f km (TERRAIN_MAX %.2f)", peak, TERRAIN_MAX);
    CHECK(least > 0.03f, "the eye put on the ground at %.4f, %.4f is %.0f m above it", where.x, where.y, 1000 * least);

    // The levels a frame reads reach as far as its rays go, from any height the eye is kept to.
    for (double up : {0.5, 5.0, 30.0, 84.0, 150.0, 420.0, 1000.0, 3000.0}) {
      Scene s = default_scene();
      s.loop_s = 0;
      s.camera = {{0, {-30, up, -30}, {-30, 0, -100}, 50}};
      FrameParams p = build_frame(s, tl, 1.0, &k, &held);
      float reach = relief_texel(p.relief_max) * RELIEF_REACH, far = march_reach(alt_flat(p.cam.pos));
      // the furthest water in view, a lake as high as any summit
      float water = fminf(far, sqrtf(2 * PLANET_R * alt_flat(p.cam.pos)) + sqrtf(2 * PLANET_R * TERRAIN_MAX));
      CHECK(p.relief_max < RELIEF_LEVELS && p.relief_min <= p.relief_max && reach >= far + 50 && reach >= water + 80,
            "from %.1f km rays go %.0f km, the ground %.0f (levels %d to %d)", up, far, reach, p.relief_min, p.relief_max);
    }
  }

  // What drifts with the time starts over without a jump: each rate times the period is whole
  // periods of the noise.
  {
    double wave = 0;
    auto over = [&](float rate) { wave = std::max(wave, std::fabs(std::remainder(std::round(rate * 1e4) / 1e4 * WAVE_PERIOD, NOISE_N))); };
    for (int i = 0; i < WAVES; i++) over(WAVE_RATE(i));
    over(GUST_RATE_X);
    over(GUST_RATE_Z);
    CHECK(wave < 1e-6, "the waves jump by %g of the noise's lattice", wave);
    double fine = std::remainder((double)CLOUD_FINE_FREQ * CLOUD_TILE_KM / CLOUD_DET_KM, 1.0);
    CHECK(std::fabs(fine) < 1e-6, "the clouds' finest detail jumps by %g of its volume", fine);
  }

  // `reel` never leaves a short file under a frame's name.
  {
    std::vector<uint8_t> px(3 * 64 * 64, 7);
    CHECK(!write_ppm("/dev/full", 64, 64, px), "a frame that did not fit on the disk is reported");
    CHECK(write_ppm("/dev/null", 64, 64, px), "one that did is not");
    CHECK(partial_name("/x/00001.ppm") != partial_name("/x/00001.ppm"), "two writers of one frame share a file");
    char dir[] = "/tmp/fleet-ppm-XXXXXX";
    CHECK(mkdtemp(dir) != nullptr, "mkdtemp");
    std::string frame = std::string(dir) + "/00001.ppm";
    CHECK(publish_ppm(frame, 64, 64, px) && access(frame.c_str(), F_OK) == 0, "a frame is published under its name");
    unlink(frame.c_str());
    CHECK(rmdir(dir) == 0, "a published frame leaves nothing beside it");
  }
  DONE();
}
