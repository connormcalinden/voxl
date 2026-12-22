// Parity harness for patches/x264/*.patch.
// Encodes deterministic 1-thread (CRF + VBV + tight VBV) and 4-thread sliced (CRF,
// plus 4-thread lookahead) sequences exercising keyframes, paint-over CRF shifts,
// non-mod-16 resolutions, and partial/corner/scroll/mixed macroblock damage maps.
//
// One line per case. Output must be stock x264's bit for bit, unless the line says "free": the
// patches cut sliced threads' slices elsewhere, and code macroblocks a damage rectangle covers
// but didn't change (mode 5) as unchanged. recon= is a hash of the pictures the encoder
// reconstructed, for all but the last frame; with STREAM=file the stream goes there, and
// x264_decode.c must decode it to the same.
//
// From tembo/voxl#149, extended with the desktop builds' settings. desktop/build runs it on
// x86-64 and ARM against stock x264.

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <x264.h>
#include "recon_hash.h"
#include <sys/mman.h>
#include <unistd.h>

// Which case to run (-1: all), so slow targets can spread them over processes.
enum { CASES = 46 };
static int only = -1, next_case = 0;

// A plane whose last byte is followed by an unmapped page: reading past it crashes.
static uint8_t *guarded(size_t n) {
    size_t page = (size_t)sysconf(_SC_PAGESIZE), len = (n + page - 1) / page * page;
    uint8_t *p = mmap(NULL, len + page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED || mprotect(p + len, page, PROT_NONE)) {
        fprintf(stderr, "mmap failed\n");
        exit(1);
    }
    return p + len - n;
}

static uint64_t fnv1a(uint64_t h, const uint8_t *p, size_t n) {
    for (size_t i = 0; i < n; i++) {
        h ^= p[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static double now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000.0 + ts.tv_nsec / 1e6;
}

// Text lines on a flat page (mode 5).
static uint8_t page(int x, int y) {
    int line = y / 20, row = y % 20;
    if (row < 4 || row > 15 || x / 9 % 7 == line % 7 || x > 500 + line * 97 % 700) return 235;
    return (uint8_t)(((x / 9 * 31 + line * 17 + (x % 9) * (row / 2)) >> 2) % 3 ? 235 : 40);
}

// `preset`: a trailing + adds voxl's subpixel search. `pad`: bytes of row padding, as capture
// buffers have. `nv12`: the macOS input format.
static void run(const char *name, const char *preset, int nv12, int pad, int w, int h,
                int threads, int lookahead_threads, int max_kbps, int mode) {
    if (only >= 0 && only != next_case++) return;
    int csp = nv12 ? X264_CSP_NV12 : X264_CSP_I420;
    x264_param_t param;
    char preset_name[32];
    snprintf(preset_name, sizeof preset_name, "%s", preset);
    int plus = preset[strlen(preset) - 1] == '+';
    if (plus) preset_name[strlen(preset) - 1] = 0;
    x264_param_default_preset(&param, preset_name, "zerolatency");
    if (plus && param.analyse.i_subpel_refine < 1) param.analyse.i_subpel_refine = 1;
    param.i_width = w;
    param.i_height = h;
    param.i_csp = csp;
    param.i_fps_num = 60;
    param.i_fps_den = 1;
    param.i_timebase_num = 1;
    param.i_timebase_den = 1000;
    param.b_vfr_input = 0;
    param.b_deterministic = 1;
    param.i_threads = threads;
    param.i_lookahead_threads = lookahead_threads;
    param.b_sliced_threads = threads > 1;
    param.i_slice_count = threads;
    param.i_keyint_max = X264_KEYINT_MAX_INFINITE;
    param.i_keyint_min = 1;
    param.i_scenecut_threshold = 0;
    param.b_intra_refresh = 0;
    param.i_bframe = 0;
    param.b_annexb = 1;
    param.b_repeat_headers = 1;
    param.b_aud = 0;
    param.i_log_level = X264_LOG_ERROR;
    param.rc.i_rc_method = X264_RC_CRF;
    param.rc.f_rf_constant = 24.0f;
    param.rc.i_lookahead = 0;
    param.analyse.i_me_method = X264_ME_UMH;
    param.analyse.i_me_range = 64;
    param.analyse.b_mb_info = 1;
    param.i_sync_lookahead = 0;
    param.rc.b_mb_tree = 0;
    if (max_kbps > 0) {
        param.rc.i_vbv_max_bitrate = max_kbps;
        param.rc.i_vbv_buffer_size = (max_kbps * 5 + 239) / 240;
    }
    x264_param_apply_profile(&param, "high");
    const char *path = getenv("STREAM");
    FILE *stream = path ? fopen(path, "wb") : NULL;

    x264_t *enc = x264_encoder_open(&param);
    if (!enc) {
        fprintf(stderr, "x264_encoder_open failed for %s\n", name);
        exit(1);
    }

    int mb_w = (w + 15) / 16;
    int mb_h = (h + 15) / 16;
    int mbs = mb_w * mb_h;
    int cw = (w + 1) / 2;
    int ch = (h + 1) / 2;
    int sy = w + pad, sc = (nv12 ? cw * 2 : cw) + pad;
    uint8_t *y = guarded((size_t)sy * h);
    uint8_t *u = guarded((size_t)sc * ch);
    uint8_t *v = guarded((size_t)sc * ch);
    uint8_t *info = malloc((size_t)mbs);
    if (!y || !u || !v || !info) {
        fprintf(stderr, "malloc failed\n");
        exit(1);
    }

    for (int r = 0; r < h; r++)
        for (int c = 0; c < w; c++)
            y[r * sy + c] = (uint8_t)((c * 3 + r * 5) ^ ((c / 16) * 17));
    memset(u, 128, (size_t)sc * ch);
    memset(v, 128, (size_t)sc * ch);

    x264_picture_t pic, pic_out;
    x264_picture_init(&pic);
    pic.img.i_csp = csp;
    pic.img.i_plane = nv12 ? 2 : 3;
    pic.img.plane[0] = y;
    pic.img.plane[1] = u;
    pic.img.plane[2] = nv12 ? NULL : v;
    pic.img.i_stride[0] = sy;
    pic.img.i_stride[1] = sc;
    pic.img.i_stride[2] = nv12 ? 0 : sc;

    uint64_t hash = 14695981039346656037ULL;
    size_t total_bytes = 0;
    double t0 = 0;
    int nframes = 80, shift = 0;
    uint64_t recon = RECON_SEED;
    x264_image_t last = {0};
    for (int f = 0; f < nframes; f++) {
        if (f == 10) t0 = now_ms();
        memset(info, X264_MBINFO_CONSTANT, (size_t)mbs);
        int force_idr = (f == 0 || f == 45);
        if (f == 30) {
            param.rc.f_rf_constant = 16.0f;
            x264_encoder_reconfig(enc, &param);
        } else if (f == 33) {
            param.rc.f_rf_constant = 24.0f;
            x264_encoder_reconfig(enc, &param);
        }

        if (mode == 0) {
            int x0 = (100 + (f % 5) * 16) % (w - 256);
            int y0 = (100 + (f % 3) * 16) % (h - 256);
            for (int r = y0; r < y0 + 256; r++)
                for (int c = x0; c < x0 + 256; c++)
                    y[r * sy + c] = (uint8_t)((c + r * 3 + f * 13) & 0xff);
            for (int ry = y0 / 16; ry < (y0 + 256 + 15) / 16; ry++)
                for (int rx = x0 / 16; rx < (x0 + 256 + 15) / 16; rx++)
                    info[ry * mb_w + rx] = 0;
        } else if (mode == 1) {
            int boxes[2][4] = {{0, 0, 256, 160}, {w - 256, h - 160, w, h}};
            for (int b = 0; b < 2; b++) {
                for (int r = boxes[b][1]; r < boxes[b][3]; r++)
                    for (int c = boxes[b][0]; c < boxes[b][2]; c++)
                        y[r * sy + c] = (uint8_t)((c * 7 + r + f * 19 + b * 55) & 0xff);
                for (int ry = boxes[b][1] / 16; ry < (boxes[b][3] + 15) / 16; ry++)
                    for (int rx = boxes[b][0] / 16; rx < (boxes[b][2] + 15) / 16; rx++)
                        info[ry * mb_w + rx] = 0;
            }
        } else if (mode == 2) {
            int x0 = 128, y0 = 64;
            int bw = (w * 3 / 4) & ~15, bh = (h * 3 / 4) & ~15;
            for (int r = y0; r < y0 + bh; r++)
                for (int c = x0; c < x0 + bw; c++)
                    y[r * sy + c] = (uint8_t)(((c / 7) ^ ((r + f * 8) / 11)) * 37);
            for (int ry = y0 / 16; ry < (y0 + bh + 15) / 16; ry++)
                for (int rx = x0 / 16; rx < (x0 + bw + 15) / 16; rx++)
                    info[ry * mb_w + rx] = 0;
        } else if (mode == 4) {
            // A fade, which weighted prediction codes, beside a strip that stays, with frames
            // without a damage map.
            int k = f % 40 < 20 ? 64 - f % 40 * 2 : 26;
            for (int r = 0; r < h; r++)
                for (int c = f ? 96 : 0; c < w; c++)
                    y[r * sy + c] = (uint8_t)(16 + page(c, r) * k / 64);
            for (int i = 0; f % 40 < 20 && i < mbs; i++)
                if (i % mb_w >= 6) info[i] = 0;
        } else if (mode == 5) {
            // A page scrolled in a window, reported as one rectangle.
            shift += f % 25 < 20 ? f % 25 : 0;
            int x1 = (w * 5 / 6) & ~15, y1 = (h * 5 / 6) & ~15;
            for (int r = 32; r < y1; r++)
                for (int c = 48; c < x1; c++)
                    y[r * sy + c] = page(c, r + shift);
            for (int ry = 2; ry < y1 / 16; ry++)
                memset(info + ry * mb_w + 3, 0, (size_t)(x1 / 16 - 3));
        } else {
            // Mode 3: alternates full-screen changes with partial changes to exercise
            // transitions between all-changed rows and skipped rows.
            if (f % 3 == 0) {
                for (int r = 0; r < h; r++)
                    for (int c = 0; c < w; c++)
                        y[r * sy + c] = (uint8_t)(((c * 5 + r * 3 + f * 17) ^ (r >> 3)) & 0xff);
                memset(info, 0, (size_t)mbs);
            } else {
                int x0 = 64, y0 = 48;
                for (int r = y0; r < y0 + 160; r++)
                    for (int c = x0; c < x0 + 256; c++)
                        y[r * sy + c] = (uint8_t)((c * 3 + r * 7 + f * 29) & 0xff);
                for (int ry = y0 / 16; ry < (y0 + 160 + 15) / 16; ry++)
                    for (int rx = x0 / 16; rx < (x0 + 256 + 15) / 16; rx++)
                        info[ry * mb_w + rx] = 0;
            }
        }

        // Colour changes with the luma, inside the same macroblocks.
        for (int my = 0; my < mb_h && mode < 4; my++)
            for (int mx = 0; mx < mb_w; mx++) {
                if (info[my * mb_w + mx]) continue;
                for (int r = my * 8; r < my * 8 + 8 && r < ch; r++)
                    for (int c = mx * 8; c < mx * 8 + 8 && c < cw; c++) {
                        uint8_t cb = (uint8_t)(100 + ((c + f * 3) & 31)), cr = (uint8_t)(140 - ((r + f) & 31));
                        if (nv12) {
                            u[r * sc + c * 2] = cb;
                            u[r * sc + c * 2 + 1] = cr;
                        } else {
                            u[r * sc + c] = cb;
                            v[r * sc + c] = cr;
                        }
                    }
            }

        pic.i_type = force_idr ? X264_TYPE_IDR : X264_TYPE_AUTO;
        pic.i_pts = f * 16;
        pic.prop.mb_info = force_idr || (mode == 4 && f % 7 == 3) ? NULL : info;
        pic.prop.mb_info_free = NULL;

        x264_nal_t *nals = NULL;
        int nnal = 0;
        int sz = x264_encoder_encode(enc, &nals, &nnal, &pic, &pic_out);
        if (sz < 0) {
            fprintf(stderr, "x264_encoder_encode failed on frame %d of %s\n", f, name);
            exit(1);
        }
        // The frame before is finished only now: with sliced threads, x264 deblocks a frame after
        // it has returned it. Its buffer isn't reused before the next frame.
        if (f)
            recon = recon_hash(recon, last.plane[0], last.i_stride[0], last.plane[1],
                               last.plane[1] + 1, last.i_stride[1], 2, w, h);
        last = pic_out.img;
        if (sz > 0) {
            hash = fnv1a(hash, nals[0].p_payload, (size_t)sz);
            total_bytes += (size_t)sz;
            if (stream) fwrite(nals[0].p_payload, 1, (size_t)sz, stream);
        }
    }

    double ms = (now_ms() - t0) / (nframes - 10);
    printf("%-24s %4dx%-4d %dt la=%d vbv=%-5d hash=%016llx bytes=%-8zu recon=%016llx%s %.3f ms/f\n",
           name, w, h, threads, lookahead_threads, max_kbps, (unsigned long long)hash, total_bytes,
           (unsigned long long)recon, threads > 1 || mode == 5 ? " free" : "", ms);

    x264_encoder_close(enc);
    if (stream) fclose(stream);
    free(info);
}

#define run_case(name, ...) run(name, "ultrafast", 0, 0, __VA_ARGS__)

int main(int argc, char **argv) {
    if (argc > 1) only = atoi(argv[1]);
    if (only >= CASES) return 1;
    // 1-thread deterministic cases (CRF, VBV, tight VBV, non-mod-16, mixed full+partial)
    run_case("small_crf_1t", 2560, 1600, 1, 0, 0, 0);
    run_case("small_vbv_1t", 2560, 1600, 1, 0, 30000, 0);
    run_case("small_tight_1t", 2560, 1600, 1, 0, 2000, 0);
    run_case("corners_vbv_1t", 1366, 770, 1, 0, 10000, 1);
    run_case("scroll_vbv_1t", 1920, 1080, 1, 0, 15000, 2);
    run_case("mixed_vbv_1t", 1366, 770, 1, 0, 15000, 3);

    // 4-thread sliced cases (VBV off: stock x264's cross-slice VBV estimation is
    // unsynchronized and nondeterministic even without our patches).
    run_case("small_crf_4t_sliced", 2560, 1600, 4, 0, 0, 0);
    run_case("corners_crf_4t_sliced", 2560, 1600, 4, 0, 0, 1);
    run_case("scroll_crf_4t_sliced", 2560, 1600, 4, 0, 0, 2);
    run_case("1366_crf_4t_sliced", 1366, 770, 4, 0, 0, 1);
    run_case("mixed_crf_4t_sliced", 1366, 770, 4, 0, 0, 3);
    run_case("small_crf_4t_la4", 2560, 1600, 4, 4, 0, 0);
    run_case("corners_crf_4t_la4", 2560, 1600, 4, 4, 0, 1);

    // As the desktop builds run it: macOS passes padded NV12 on 1-4 threads.
    run("nv12_small_vbv_1t", "ultrafast", 1, 64, 2560, 1600, 1, 0, 30000, 0);
    run("nv12_corners_vbv_1t", "ultrafast", 1, 26, 1366, 770, 1, 0, 10000, 1);
    run("nv12_mixed_vbv_1t", "ultrafast", 1, 0, 1366, 770, 1, 0, 15000, 3);
    run("nv12_small_crf_3t", "ultrafast", 1, 64, 2560, 1600, 3, 0, 0, 0);
    run("nv12_scroll_crf_3t", "ultrafast", 1, 64, 2056, 1328, 3, 0, 0, 2);
    run("nv12_mixed_crf_4t", "ultrafast", 1, 26, 1366, 770, 4, 0, 0, 3);
    // superfast adds partitions, deblocking and CABAC. (Its sliced encodes of full-screen
    // changes differ from run to run in stock x264 too, so there is no such case.)
    run("sf_small_vbv_1t", "superfast", 0, 0, 2560, 1440, 1, 0, 100000, 0);
    run("sf_mixed_vbv_1t", "superfast", 0, 0, 1366, 770, 1, 0, 15000, 3);
    run("sf_corners_crf_8t", "superfast", 0, 0, 2560, 1440, 8, 0, 0, 1);
    run("sf_nv12_scroll_1t", "superfast", 1, 64, 1920, 1080, 1, 0, 15000, 2);
    // Pictures taken in on lookahead threads, which one encoder thread leaves deterministic.
    run("la_small_sf", "superfast", 0, 0, 2560, 1440, 1, 4, 100000, 0);
    run("la_mixed_sf", "superfast", 0, 0, 1366, 768, 1, 3, 15000, 3);
    run("la_scroll_sf", "superfast", 0, 64, 1920, 1080, 1, 4, 100000, 2);
    run("la_nv12_mixed", "ultrafast+", 1, 26, 1366, 768, 1, 3, 15000, 3);
    run("la_nv12_scroll", "ultrafast+", 1, 64, 1920, 1080, 1, 2, 60000, 2);
    // Fades and frames without a damage map.
    run("fade_uf", "ultrafast+", 1, 0, 1366, 768, 1, 1, 15000, 4);
    run("fade_sf", "superfast", 0, 0, 1366, 768, 1, 1, 15000, 4);
    run("fade_sf_la", "superfast", 0, 0, 1366, 768, 1, 4, 0, 4);
    // Other presets, and a height with few macroblock rows.
    run("vf_corners", "veryfast", 0, 0, 1366, 768, 1, 4, 15000, 1);
    run("fast_mixed", "fast", 0, 0, 1366, 768, 1, 4, 15000, 3);
    run("medium_corners", "medium", 0, 0, 1366, 768, 1, 1, 15000, 1);
    run("small_height", "superfast", 0, 0, 640, 272, 1, 4, 5000, 3);
    // As they are streamed: a scrolled page, sliced.
    run("page_sf_1t", "superfast", 0, 0, 1920, 1080, 1, 1, 200000, 5);
    run("page_sf_2t", "superfast", 0, 0, 1366, 768, 2, 0, 200000, 5);
    run("page_sf_3t", "superfast", 0, 0, 1366, 768, 3, 0, 5000, 5);
    run("page_sf_4t", "superfast", 0, 0, 1920, 1080, 4, 0, 200000, 5);
    run("page_sf_8t", "superfast", 0, 0, 1366, 768, 8, 0, 200000, 5);
    run("page_uf_2t", "ultrafast+", 1, 26, 1366, 768, 2, 0, 60000, 5);
    run("page_uf_3t", "ultrafast+", 1, 64, 1920, 1080, 3, 0, 60000, 5);
    run("page_uf_4t", "ultrafast", 1, 0, 1366, 768, 4, 0, 5000, 5);
    run("corners_sf_4t", "superfast", 0, 0, 1366, 768, 4, 0, 15000, 1);
    run("mixed_uf_8t", "ultrafast+", 1, 0, 1366, 768, 8, 0, 60000, 3);
    run("fade_sf_4t", "superfast", 0, 0, 1366, 768, 4, 0, 15000, 4);
    return 0;
}
