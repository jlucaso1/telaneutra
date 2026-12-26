// TTFF benchmark client for libtorrent-rasterbar, companion to
// ttff_bench.rs (same virtual-player load, same JSON contract).
// Not part of the app: built only by `ttff_bench bench --lt-prefix`
// against a libtorrent install/extracted .debs. See
// docs/ttff-results.md.
//
// Modes:
//   deadline  sequential off; head/tail/critical window driven by
//             set_piece_deadline with staggered deadlines (the
//             streaming mechanism telaneutra's picker wants).
//   seq       sequential_download + first/last piece priority
//             (qBittorrent-style sequential baseline).
// Discovery is the local UDP tracker in the magnet only: DHT, LSD,
// UPnP/NAT-PMP and uTP are disabled (TCP only, like the rqbit arms).

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/torrent_handle.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>

#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <string>
#include <thread>
#include <unistd.h>
#include <vector>

namespace lt = libtorrent;
using Clock = std::chrono::steady_clock;

static double ms_since(Clock::time_point start) {
    return std::chrono::duration<double, std::milli>(Clock::now() - start).count();
}

static std::string arg(int argc, char** argv, const char* name, const char* dflt) {
    for (int i = 1; i + 1 < argc; ++i)
        if (std::strcmp(argv[i], name) == 0) return argv[i + 1];
    return dflt;
}

struct Player {
    lt::torrent_handle handle;
    std::string file_path;
    std::int64_t file_len = 0;
    int piece_len = 0;
    int num_pieces = 0;
    std::int64_t chunk = 0;  // one second of media, bytes
    bool deadline_mode = true;
    Clock::time_point start;

    int piece_of(std::int64_t offset) const {
        return static_cast<int>(offset / piece_len);
    }

    // Deadline policy: window pieces get staggered deadlines
    // (piece i due i piece-times from now), tail due in 500 ms on
    // the initial window. Everything else stays background priority.
    void request_window(std::int64_t offset, int chunks, bool with_tail) {
        if (!deadline_mode) return;
        for (int p = 0; p < num_pieces; ++p)
            handle.reset_piece_deadline(lt::piece_index_t(p));
        const double piece_ms =
            static_cast<double>(piece_len) * 8.0 / 5.0e6 * 1000.0;  // 5 Mbps media
        int first = piece_of(offset);
        int last = piece_of(std::min(offset + chunks * chunk, file_len - 1));
        for (int p = first; p <= last; ++p) {
            int due = static_cast<int>((p - first) * piece_ms);
            handle.set_piece_deadline(lt::piece_index_t(p), due,
                                      lt::torrent_handle::alert_when_available);
        }
        if (with_tail)
            handle.set_piece_deadline(lt::piece_index_t(num_pieces - 1), 500,
                                      lt::torrent_handle::alert_when_available);
    }

    bool wait_piece(int piece, double timeout_ms) {
        auto t0 = Clock::now();
        double last_log = -1000;
        while (!handle.have_piece(lt::piece_index_t(piece))) {
            if (std::getenv("TTFF_LT_DEBUG") && ms_since(t0) - last_log > 1000) {
                last_log = ms_since(t0);
                auto st = handle.status();
                std::fprintf(stderr,
                    "wait piece %d t=%.0f done=%lld rate=%d peers=%d state=%d\n",
                    piece, last_log, (long long)st.total_done,
                    st.download_rate, st.num_peers, (int)st.state);
            }
            if (ms_since(t0) > timeout_ms) return false;
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
        }
        return true;
    }

    // Read exactly len bytes at offset; waits for every covering
    // piece to be hash-verified (have_piece), then preads the file.
    bool read_exact(std::int64_t offset, std::vector<char>& buf) {
        int first = piece_of(offset);
        int last = piece_of(offset + static_cast<std::int64_t>(buf.size()) - 1);
        for (int p = first; p <= last; ++p)
            if (!wait_piece(p, 90000)) return false;
        int fd = ::open(file_path.c_str(), O_RDONLY);
        if (fd < 0) return false;
        std::size_t done = 0;
        while (done < buf.size()) {
            ssize_t n = ::pread(fd, buf.data() + done, buf.size() - done,
                                offset + static_cast<std::int64_t>(done));
            if (n <= 0) { ::close(fd); return false; }
            done += static_cast<std::size_t>(n);
        }
        ::close(fd);
        return true;
    }
};

static void simulate_stalls(const std::vector<double>& arrivals, double start_ms,
                            std::size_t buffered, int& stalls, double& stall_ms) {
    double slip = 0;
    for (std::size_t i = buffered; i < arrivals.size(); ++i) {
        double due = start_ms + slip + static_cast<double>(i - buffered + 1) * 1000.0;
        if (arrivals[i] > due) {
            ++stalls;
            stall_ms += arrivals[i] - due;
            slip += arrivals[i] - due;
        }
    }
}

int main(int argc, char** argv) {
    std::string mode = arg(argc, argv, "--mode", "deadline");
    std::string magnet = arg(argc, argv, "--magnet", "");
    std::string work = arg(argc, argv, "--work", "");
    std::int64_t duration = std::atoll(arg(argc, argv, "--duration-secs", "40").c_str());
    if (magnet.empty() || work.empty() || duration <= 0) {
        std::fprintf(stderr, "usage: ttff_libtorrent --mode deadline|seq --magnet M --work DIR\n");
        return 1;
    }
    std::string mkdir = "mkdir -p '" + work + "'";
    if (std::system(mkdir.c_str()) != 0) return 1;

    Player player;
    player.deadline_mode = mode != "seq";
    player.start = Clock::now();

    lt::settings_pack pack;
    pack.set_bool(lt::settings_pack::enable_dht, false);
    pack.set_bool(lt::settings_pack::enable_lsd, false);
    pack.set_bool(lt::settings_pack::enable_upnp, false);
    pack.set_bool(lt::settings_pack::enable_natpmp, false);
    pack.set_bool(lt::settings_pack::enable_outgoing_utp, false);
    pack.set_bool(lt::settings_pack::enable_incoming_utp, false);
    pack.set_bool(lt::settings_pack::allow_multiple_connections_per_ip, true);
    pack.set_str(lt::settings_pack::listen_interfaces, "127.0.0.1:0");
    pack.set_int(lt::settings_pack::connections_limit, 100);
    lt::session session(pack);

    lt::error_code ec;
    lt::add_torrent_params params = lt::parse_magnet_uri(magnet, ec);
    if (ec) { std::fprintf(stderr, "magnet: %s\n", ec.message().c_str()); return 1; }
    params.save_path = work;
    params.storage_mode = lt::storage_mode_sparse;
    if (!player.deadline_mode)
        params.flags |= lt::torrent_flags::sequential_download;
    // NOTE: starting paused blocks metadata fetch in libtorrent
    // 2.0.10 (verified), so the policy is applied right after
    // metadata; the initial background request burst is part of
    // what this arm measures.
    params.flags &= ~lt::torrent_flags::paused;
    player.handle = session.add_torrent(std::move(params), ec);
    if (ec) { std::fprintf(stderr, "add: %s\n", ec.message().c_str()); return 1; }

    // Metadata (BEP 9 from a tracker-discovered seeder).
    while (!player.handle.status().has_metadata) {
        if (ms_since(player.start) > 60000) {
            std::fprintf(stderr, "metadata timeout\n");
            return 1;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(2));
    }
    double metadata_ms = ms_since(player.start);
    auto info = player.handle.torrent_file();
    player.file_len = info->total_size();
    player.piece_len = info->piece_length();
    player.num_pieces = info->num_pieces();
    player.chunk = player.file_len / duration;
    player.file_path = work + "/" + info->name();
    player.handle.file_priority(lt::file_index_t(0), lt::top_priority);
    if (!player.deadline_mode) {
        // First/last pieces first, qBittorrent-style.
        player.handle.piece_priority(lt::piece_index_t(0), lt::top_priority);
        player.handle.piece_priority(lt::piece_index_t(player.num_pieces - 1),
                                     lt::top_priority);
    }
    player.request_window(0, 8, true);

    std::vector<char> head(256 * 1024);
    if (!player.read_exact(0, head)) { std::fprintf(stderr, "head read\n"); return 1; }
    double head_ms = ms_since(player.start);
    bool ebml = head.size() >= 4 && static_cast<unsigned char>(head[0]) == 0x1A &&
                static_cast<unsigned char>(head[1]) == 0x45 &&
                static_cast<unsigned char>(head[2]) == 0xDF &&
                static_cast<unsigned char>(head[3]) == 0xA3;
    bool cluster = false;
    for (std::size_t i = 0; i + 4 <= head.size(); ++i) {
        if (static_cast<unsigned char>(head[i]) == 0x1F &&
            static_cast<unsigned char>(head[i + 1]) == 0x43 &&
            static_cast<unsigned char>(head[i + 2]) == 0xB6 &&
            static_cast<unsigned char>(head[i + 3]) == 0x75)
            cluster = true;
    }
    std::vector<char> tail(64 * 1024);
    if (!player.read_exact(player.file_len - static_cast<std::int64_t>(tail.size()), tail)) {
        std::fprintf(stderr, "tail read\n");
        return 1;
    }
    double tail_ms = ms_since(player.start);
    double demux_ms = (ebml && cluster) ? tail_ms : NAN;

    auto read_chunks = [&](std::int64_t offset, int count, std::vector<double>& arrivals) {
        std::vector<char> buf(static_cast<std::size_t>(player.chunk));
        for (int i = 0; i < count; ++i) {
            if (!player.read_exact(offset + i * player.chunk, buf)) return false;
            arrivals.push_back(ms_since(player.start));
        }
        return true;
    };

    std::vector<double> phase_a;
    if (!read_chunks(0, 8, phase_a)) { std::fprintf(stderr, "phase A\n"); return 1; }
    double ttff_ms = std::max(demux_ms, phase_a[1]);
    int stalls = 0;
    double stall_ms = 0;
    simulate_stalls(phase_a, ttff_ms, 2, stalls, stall_ms);

    auto seek_phase = [&](double frac, int chunks, double& first_ms, double& buffer_ms) {
        std::int64_t offset = static_cast<std::int64_t>(player.file_len * frac);
        auto seek_start = Clock::now();
        player.request_window(offset, chunks, false);
        std::vector<char> first(64 * 1024);
        if (!player.read_exact(offset, first)) return false;
        first_ms = ms_since(seek_start);
        std::vector<double> arrivals;
        if (!read_chunks(offset, chunks, arrivals)) return false;
        buffer_ms = ms_since(seek_start);
        double base = std::chrono::duration<double, std::milli>(
                          seek_start - player.start).count();
        for (double& a : arrivals) a -= base;
        simulate_stalls(arrivals, arrivals[1], 2, stalls, stall_ms);
        return true;
    };
    double seek50_first = 0, seek50_buffer = 0, seek90_first = 0, seek90_buffer = 0;
    if (!seek_phase(0.5, 4, seek50_first, seek50_buffer) ||
        !seek_phase(0.9, 3, seek90_first, seek90_buffer)) {
        std::fprintf(stderr, "seek phase\n");
        return 1;
    }

    double total_ms = ms_since(player.start);
    lt::torrent_status status = player.handle.status();
    std::int64_t progress = status.total_done;
    double throughput = static_cast<double>(progress) * 8.0 / (total_ms / 1000.0);
    std::printf(
        "{\"engine\":\"lt-%s\",\"metadata_ms\":%.1f,\"head_ms\":%.1f,\"tail_ms\":%.1f,"
        "\"demux_ms\":%.1f,\"ttff_ms\":%.1f,\"seek50_first_ms\":%.1f,"
        "\"seek50_buffer_ms\":%.1f,\"seek90_first_ms\":%.1f,\"seek90_buffer_ms\":%.1f,"
        "\"stalls\":%d,\"stall_ms\":%.1f,\"throughput_bps\":%.0f,"
        "\"progress_bytes\":%lld,\"peers\":%d,\"total_ms\":%.1f,"
        "\"file_len\":%lld,\"chunk_bytes\":%lld}\n",
        mode.c_str(), metadata_ms, head_ms, tail_ms, demux_ms, ttff_ms,
        seek50_first, seek50_buffer, seek90_first, seek90_buffer, stalls, stall_ms,
        throughput, static_cast<long long>(progress), status.num_peers, total_ms,
        static_cast<long long>(player.file_len),
        static_cast<long long>(player.chunk));
    return 0;
}
