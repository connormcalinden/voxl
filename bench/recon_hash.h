// The hash x264_parity.c and x264_decode.c compare pictures by.
#include <stdint.h>
#include <string.h>

#define RECON_SEED 14695981039346656037ULL

static uint64_t recon_row(uint64_t h, const uint8_t *p, int n, int step) {
    for (int i = 0; i < n; i += 8) {
        uint8_t b[8] = {0};
        for (int j = 0; j < 8 && i + j < n; j++) b[j] = p[(i + j) * step];
        uint64_t v;
        memcpy(&v, b, 8);
        h = (h ^ v) * 1099511628211ULL;
        h ^= h >> 29;
    }
    return h;
}

// `step`: bytes from one chroma sample to the next.
static uint64_t recon_hash(uint64_t h, const uint8_t *y, int sy, const uint8_t *u, const uint8_t *v,
                           int sc, int step, int width, int height) {
    for (int r = 0; r < height; r++) h = recon_row(h, y + r * sy, width, 1);
    for (int r = 0; r < (height + 1) / 2; r++) {
        h = recon_row(h, u + r * sc, (width + 1) / 2, step);
        h = recon_row(h, v + r * sc, (width + 1) / 2, step);
    }
    return h;
}
