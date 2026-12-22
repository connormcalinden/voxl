// Decodes a stream x264_parity.c wrote with OpenH264 and prints recon=<hash> of its pictures, all
// but the last, which must be what the encoder reconstructed. Any decoding error is fatal.
//
//   cc x264_decode.c -lopenh264 && ./a.out stream.h264

#include <stdio.h>
#include <stdlib.h>
#include <wels/codec_api.h>
#include "recon_hash.h"

static ISVCDecoder *dec;
static uint64_t hash = RECON_SEED, before = RECON_SEED;
static int pictures, shown;

static void output(uint8_t **plane, const SBufferInfo *info) {
    const SSysMEMBuffer *b = &info->UsrData.sSystemBuffer;
    if (info->iBufferStatus != 1) return;
    before = hash;
    hash = recon_hash(hash, plane[0], b->iStride[0], plane[1], plane[2], b->iStride[1], 1,
                      b->iWidth, b->iHeight);
    shown++;
}

static void decode(const uint8_t *p, size_t n) {
    uint8_t *plane[3] = {0};
    SBufferInfo info = {0};
    DECODING_STATE e = (*dec)->DecodeFrameNoDelay(dec, p, (int)n, plane, &info);
    if (e != dsErrorFree) {
        fprintf(stderr, "picture %d: decoding failed (%d)\n", pictures, (int)e);
        exit(1);
    }
    output(plane, &info);
    pictures++;
}

int main(int argc, char **argv) {
    FILE *f = argc > 1 ? fopen(argv[1], "rb") : NULL;
    if (!f || fseek(f, 0, SEEK_END)) return 1;
    size_t n = (size_t)ftell(f), start = 0;
    uint8_t *s = malloc(n);
    rewind(f);
    if (!s || fread(s, 1, n, f) != n) return 1;
    SDecodingParam param = {0};
    param.uiTargetDqLayer = 255;
    param.eEcActiveIdc = ERROR_CON_DISABLE;
    param.sVideoProperty.eVideoBsType = VIDEO_BITSTREAM_AVC;
    if (WelsCreateDecoder(&dec) || (*dec)->Initialize(dec, &param)) return 1;
    // A picture ends where headers or a slice that starts at macroblock 0 follow a slice.
    int slices = 0;
    for (size_t i = 0; i + 4 < n; i++) {
        if (s[i] || s[i + 1] || s[i + 2] != 1) continue;
        int type = s[i + 3] & 31, slice = type == 1 || type == 5;
        if (slices && (!slice || s[i + 4] & 0x80)) {
            size_t end = i && !s[i - 1] ? i - 1 : i;
            decode(s + start, end - start);
            start = end;
            slices = 0;
        }
        slices += slice;
        i += 3;
    }
    decode(s + start, n - start);
    // High profile pictures come out late, in case B-frames follow.
    for (int waiting = pictures - shown; waiting > 0; waiting--) {
        uint8_t *plane[3] = {0};
        SBufferInfo info = {0};
        (*dec)->FlushFrame(dec, plane, &info);
        output(plane, &info);
    }
    if (shown != pictures) {
        fprintf(stderr, "%d of %d pictures decoded\n", shown, pictures);
        return 1;
    }
    printf("recon=%016llx pictures=%d\n", (unsigned long long)before, pictures);
    return 0;
}
