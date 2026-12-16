/* AES-128 encryption (FIPS-197). The S-box and Rcon tables are embedded as
 * static const (generated from the original GF(2^8) derivation), so the
 * encryption path has no shared mutable lazy-init state and is thread-safe.
 * Only the test-suite vectors pin the behaviour down externally. */
#include "netease/aes.h"
#include "netease/util.h"
#include <string.h>

static const uint8_t SBOX[256] = {
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
};
static const uint8_t RCON[10] = {
    0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36,
};

static uint8_t xtime(uint8_t a) {
    return (uint8_t)((a << 1) ^ ((a & 0x80) ? 0x1b : 0x00));
}
static uint8_t gf_mul(uint8_t a, uint8_t b) { /* bitwise multiply in GF(2^8) */
    uint8_t p = 0;
    while (b) {
        if (b & 1) p ^= a;
        a = xtime(a);
        b >>= 1;
    }
    return p;
}

void ne_aes128_init(ne_aes128 *ctx, const uint8_t key[16]) {
    /* key expansion: 44 big-endian words as flat bytes */
    uint8_t *w = ctx->round_keys;
    memcpy(w, key, 16);
    for (int i = 4; i < 44; i++) {
        uint8_t t[4];
        memcpy(t, w + (i - 1) * 4, 4);
        if (i % 4 == 0) {
            /* RotWord */
            uint8_t tmp = t[0];
            t[0] = t[1]; t[1] = t[2]; t[2] = t[3]; t[3] = tmp;
            /* SubWord */
            for (int k = 0; k < 4; k++) t[k] = SBOX[t[k]];
            t[0] ^= RCON[i / 4 - 1];
        }
        for (int k = 0; k < 4; k++)
            w[i * 4 + k] = (uint8_t)(w[(i - 4) * 4 + k] ^ t[k]);
    }
}

void ne_aes128_encrypt_block(const ne_aes128 *ctx, const uint8_t in[16], uint8_t out[16]) {
    uint8_t s[16]; /* s[j], j = row + 4*col */
    const uint8_t *w = ctx->round_keys;

    for (int j = 0; j < 16; j++) s[j] = (uint8_t)(in[j] ^ w[j]);

    for (int round = 1; round <= 10; round++) {
        const uint8_t *rk = w + round * 16;

        /* SubBytes */
        for (int j = 0; j < 16; j++) s[j] = SBOX[s[j]];

        /* ShiftRows: row r rotates left by r */
        if (round < 10) { /* (also valid for round 10, but fold into same loop) */
        }
        uint8_t t[16];
        for (int r = 1; r < 4; r++)
            for (int c = 0; c < 4; c++)
                t[r + 4 * c] = s[r + 4 * ((c + r) % 4)];
        for (int r = 1; r < 4; r++)
            for (int c = 0; c < 4; c++)
                s[r + 4 * c] = t[r + 4 * c];

        /* MixColumns (skipped in the final round) */
        if (round < 10) {
            for (int c = 0; c < 4; c++) {
                uint8_t *p = s + 4 * c;
                uint8_t a0 = p[0], a1 = p[1], a2 = p[2], a3 = p[3];
                p[0] = (uint8_t)(gf_mul(a0, 2) ^ gf_mul(a1, 3) ^ a2 ^ a3);
                p[1] = (uint8_t)(a0 ^ gf_mul(a1, 2) ^ gf_mul(a2, 3) ^ a3);
                p[2] = (uint8_t)(a0 ^ a1 ^ gf_mul(a2, 2) ^ gf_mul(a3, 3));
                p[3] = (uint8_t)(gf_mul(a0, 3) ^ a1 ^ a2 ^ gf_mul(a3, 2));
            }
        }

        /* AddRoundKey */
        for (int j = 0; j < 16; j++) s[j] ^= rk[j];
    }
    memcpy(out, s, 16);
}

static uint8_t *aes_pad_encrypt(const uint8_t *in, size_t n, size_t *out_len,
                                int cbc, const uint8_t key[16], const uint8_t iv[16]) {
    size_t pad = 16 - (n % 16);            /* PKCS#7: always 1..16 bytes */
    size_t total = n + pad;
    uint8_t *buf = ne_xmalloc(total);
    memcpy(buf, in, n);
    memset(buf + n, (int)pad, pad);

    ne_aes128 ctx;
    ne_aes128_init(&ctx, key);

    uint8_t prev[16];
    if (cbc) memcpy(prev, iv, 16);

    for (size_t off = 0; off < total; off += 16) {
        if (cbc)
            for (int k = 0; k < 16; k++) buf[off + k] ^= prev[k];
        ne_aes128_encrypt_block(&ctx, buf + off, buf + off);
        if (cbc) memcpy(prev, buf + off, 16);
    }
    *out_len = total;
    return buf;
}

uint8_t *ne_aes_cbc_encrypt(const uint8_t *in, size_t n,
                            const uint8_t key[16], const uint8_t iv[16],
                            size_t *out_len) {
    return aes_pad_encrypt(in, n, out_len, 1, key, iv);
}
uint8_t *ne_aes_ecb_encrypt(const uint8_t *in, size_t n,
                            const uint8_t key[16], size_t *out_len) {
    return aes_pad_encrypt(in, n, out_len, 0, key, NULL);
}
