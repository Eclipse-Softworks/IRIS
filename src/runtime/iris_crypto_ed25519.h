/* iris_crypto_ed25519.h — Native IRIS modern cryptography primitives:
 *   - HMAC-SHA256 (RFC 2104 / RFC 4231) + constant-time verify
 *   - HKDF-SHA256 (RFC 5869)
 *   - ChaCha20-Poly1305 AEAD (RFC 8439)
 *   - SHA-512 (RFC 6234) + Ed25519 signatures (RFC 8032)
 *   - OS CSPRNG (BCryptGenRandom via dynamic LoadLibraryA on Windows, /dev/urandom on POSIX)
 *
 * Included by iris_ext_runtime.h -> iris_runtime.c. Uses xmalloc/xfree for
 * IRIS-managed return strings and wiped heap/stack scratch for internals.
 */

#ifndef IRIS_CRYPTO_ED25519_H
#define IRIS_CRYPTO_ED25519_H

#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#endif

static void iris_secure_zero(void *ptr, size_t len) {
  volatile uint8_t *p = (volatile uint8_t *)ptr;
  while (len--)
    *p++ = 0;
}

static int iris_crypto_hex_nibble(char c) {
  if (c >= '0' && c <= '9')
    return c - '0';
  if (c >= 'a' && c <= 'f')
    return c - 'a' + 10;
  if (c >= 'A' && c <= 'F')
    return c - 'A' + 10;
  return -1;
}

static int iris_crypto_hex_decode(const char *hex, uint8_t *out, size_t expected_bytes) {
  if (!hex || strlen(hex) != expected_bytes * 2)
    return -1;
  for (size_t i = 0; i < expected_bytes; i++) {
    int hi = iris_crypto_hex_nibble(hex[i * 2]);
    int lo = iris_crypto_hex_nibble(hex[i * 2 + 1]);
    if (hi < 0 || lo < 0)
      return -1;
    out[i] = (uint8_t)((hi << 4) | lo);
  }
  return 0;
}

static uint8_t *iris_crypto_hex_decode_alloc(const char *hex, size_t *out_len) {
  if (!hex)
    return NULL;
  size_t hlen = strlen(hex);
  if (hlen % 2 != 0)
    return NULL;
  size_t n = hlen / 2;
  uint8_t *buf = (uint8_t *)malloc(n > 0 ? n : 1);
  if (!buf)
    return NULL;
  for (size_t i = 0; i < n; i++) {
    int hi = iris_crypto_hex_nibble(hex[i * 2]);
    int lo = iris_crypto_hex_nibble(hex[i * 2 + 1]);
    if (hi < 0 || lo < 0) {
      free(buf);
      return NULL;
    }
    buf[i] = (uint8_t)((hi << 4) | lo);
  }
  *out_len = n;
  return buf;
}

static void iris_crypto_hex_encode_into(const uint8_t *src, size_t len, char *dst) {
  static const char HEX[] = "0123456789abcdef";
  for (size_t i = 0; i < len; i++) {
    dst[i * 2] = HEX[(src[i] >> 4) & 0xF];
    dst[i * 2 + 1] = HEX[src[i] & 0xF];
  }
  dst[len * 2] = '\0';
}

static char *iris_crypto_hex_encode_xmalloc(const uint8_t *src, size_t len) {
  char *out = (char *)xmalloc(len * 2 + 1);
  iris_crypto_hex_encode_into(src, len, out);
  return out;
}

/* ── OS CSPRNG ─────────────────────────────────────────────────────────────── */

static int iris_crypto_random_bytes(uint8_t *dst, size_t len) {
  if (len == 0)
    return 0;
#ifdef _WIN32
  typedef long(__stdcall * BCryptGenRandomFn)(void *, uint8_t *, unsigned long, unsigned long);
  static BCryptGenRandomFn p_bcrypt_gen = NULL;
  static int tried = 0;
  if (!tried) {
    tried = 1;
    HMODULE h = LoadLibraryA("bcrypt.dll");
    if (h)
      p_bcrypt_gen = (BCryptGenRandomFn)(void *)GetProcAddress(h, "BCryptGenRandom");
  }
  if (p_bcrypt_gen && p_bcrypt_gen(NULL, dst, (unsigned long)len, 0x00000002UL) == 0)
    return 0;
  /* Fallback to RtlGenRandom (SystemFunction036) in advapi32.dll */
  typedef unsigned char(__stdcall * RtlGenRandomFn)(void *, unsigned long);
  HMODULE adv = LoadLibraryA("advapi32.dll");
  if (adv) {
    RtlGenRandomFn p_rtl = (RtlGenRandomFn)(void *)GetProcAddress(adv, "SystemFunction036");
    if (p_rtl && p_rtl(dst, (unsigned long)len))
      return 0;
  }
  return -1;
#elif defined(__wasi__)
  /* WASI has no /dev/urandom; getentropy gives at most 256 bytes a call. */
  for (size_t got = 0; got < len;) {
    size_t part = len - got > 256 ? 256 : len - got;
    if (getentropy(dst + got, part) != 0)
      return -1;
    got += part;
  }
  return 0;
#else
  FILE *f = fopen("/dev/urandom", "rb");
  if (!f)
    return -1;
  size_t got = 0;
  while (got < len) {
    size_t r = fread(dst + got, 1, len - got, f);
    if (r == 0) {
      fclose(f);
      return -1;
    }
    got += r;
  }
  fclose(f);
  return 0;
#endif
}

/* Random bytes, or stop the program: a key or an ID that is empty or can be
 * guessed is worse than no result. */
static void iris_crypto_random_or_stop(uint8_t *dst, size_t len) {
  if (iris_crypto_random_bytes(dst, len) != 0)
    iris_panic("the operating system gave no random numbers");
}

/* A random (version 4) UUID, RFC 9562: 122 random bits, the version and the
 * variant. */
char *iris_uuid(void) {
  uint8_t b[16];
  iris_crypto_random_or_stop(b, sizeof(b));
  b[6] = (uint8_t)((b[6] & 0x0F) | 0x40);
  b[8] = (uint8_t)((b[8] & 0x3F) | 0x80);
  char *out = (char *)xmalloc(37);
  char *p = out;
  for (int i = 0; i < 16; i++) {
    if (i == 4 || i == 6 || i == 8 || i == 10)
      *p++ = '-';
    *p++ = "0123456789abcdef"[b[i] >> 4];
    *p++ = "0123456789abcdef"[b[i] & 15];
  }
  *p = '\0';
  return out;
}

char *iris_csprng_hex(int64_t num_bytes) {
  if (num_bytes < 0 || num_bytes > ((int64_t)1 << 30))
    iris_panic("the number of random bytes must be from 0 to 1073741824");
  size_t n = (size_t)num_bytes;
  uint8_t *buf = (uint8_t *)xmalloc(n ? n : 1);
  iris_crypto_random_or_stop(buf, n);
  char *out = iris_crypto_hex_encode_xmalloc(buf, n);
  iris_secure_zero(buf, n);
  xfree(buf);
  return out;
}

/* ── Self-contained SHA-256 + HMAC-SHA256 + HKDF-SHA256 ───────────────────── */

typedef struct {
  uint32_t state[8];
  uint64_t bitlen;
  uint8_t data[64];
  size_t datalen;
} IrisSha256Ctx;

static uint32_t iris_rotr32(uint32_t x, uint32_t n) {
  return (x >> n) | (x << (32 - n));
}

static void iris_sha256_transform(IrisSha256Ctx *ctx, const uint8_t block[64]) {
  static const uint32_t K[64] = {
      0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u, 0x3956c25bu, 0x59f111f1u,
      0x923f82a4u, 0xab1c5ed5u, 0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
      0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u, 0xe49b69c1u, 0xefbe4786u,
      0x0fc19dc6u, 0x240ca1ccu, 0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
      0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u, 0xc6e00bf3u, 0xd5a79147u,
      0x06ca6351u, 0x14292967u, 0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
      0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u, 0xa2bfe8a1u, 0xa81a664bu,
      0xc24b8b70u, 0xc76c51a3u, 0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
      0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u, 0x391c0cb3u, 0x4ed8aa4au,
      0x5b9cca4fu, 0x682e6ff3u, 0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
      0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u};
  uint32_t m[64];
  for (int i = 0; i < 16; i++) {
    m[i] = ((uint32_t)block[i * 4] << 24) | ((uint32_t)block[i * 4 + 1] << 16) |
           ((uint32_t)block[i * 4 + 2] << 8) | (uint32_t)block[i * 4 + 3];
  }
  for (int i = 16; i < 64; i++) {
    uint32_t s0 = iris_rotr32(m[i - 15], 7) ^ iris_rotr32(m[i - 15], 18) ^ (m[i - 15] >> 3);
    uint32_t s1 = iris_rotr32(m[i - 2], 17) ^ iris_rotr32(m[i - 2], 19) ^ (m[i - 2] >> 10);
    m[i] = m[i - 16] + s0 + m[i - 7] + s1;
  }
  uint32_t a = ctx->state[0], b = ctx->state[1], c = ctx->state[2], d = ctx->state[3];
  uint32_t e = ctx->state[4], f = ctx->state[5], g = ctx->state[6], h = ctx->state[7];
  for (int i = 0; i < 64; i++) {
    uint32_t S1 = iris_rotr32(e, 6) ^ iris_rotr32(e, 11) ^ iris_rotr32(e, 25);
    uint32_t ch = (e & f) ^ ((~e) & g);
    uint32_t t1 = h + S1 + ch + K[i] + m[i];
    uint32_t S0 = iris_rotr32(a, 2) ^ iris_rotr32(a, 13) ^ iris_rotr32(a, 22);
    uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
    uint32_t t2 = S0 + maj;
    h = g; g = f; f = e; e = d + t1;
    d = c; c = b; b = a; a = t1 + t2;
  }
  ctx->state[0] += a; ctx->state[1] += b; ctx->state[2] += c; ctx->state[3] += d;
  ctx->state[4] += e; ctx->state[5] += f; ctx->state[6] += g; ctx->state[7] += h;
}

static void iris_sha256_init(IrisSha256Ctx *ctx) {
  ctx->datalen = 0;
  ctx->bitlen = 0;
  ctx->state[0] = 0x6a09e667u; ctx->state[1] = 0xbb67ae85u;
  ctx->state[2] = 0x3c6ef372u; ctx->state[3] = 0xa54ff53au;
  ctx->state[4] = 0x510e527fu; ctx->state[5] = 0x9b05688cu;
  ctx->state[6] = 0x1f83d9abu; ctx->state[7] = 0x5be0cd19u;
}

static void iris_sha256_update(IrisSha256Ctx *ctx, const uint8_t *data, size_t len) {
  for (size_t i = 0; i < len; i++) {
    ctx->data[ctx->datalen++] = data[i];
    if (ctx->datalen == 64) {
      iris_sha256_transform(ctx, ctx->data);
      ctx->bitlen += 512;
      ctx->datalen = 0;
    }
  }
}

static void iris_sha256_final(IrisSha256Ctx *ctx, uint8_t hash[32]) {
  size_t i = ctx->datalen;
  if (i < 56) {
    ctx->data[i++] = 0x80;
    while (i < 56) ctx->data[i++] = 0x00;
  } else {
    ctx->data[i++] = 0x80;
    while (i < 64) ctx->data[i++] = 0x00;
    iris_sha256_transform(ctx, ctx->data);
    memset(ctx->data, 0, 56);
  }
  ctx->bitlen += (uint64_t)ctx->datalen * 8;
  for (int j = 0; j < 8; j++)
    ctx->data[63 - j] = (uint8_t)((ctx->bitlen >> (j * 8)) & 0xff);
  iris_sha256_transform(ctx, ctx->data);
  for (int j = 0; j < 8; j++) {
    hash[j * 4] = (uint8_t)((ctx->state[j] >> 24) & 0xff);
    hash[j * 4 + 1] = (uint8_t)((ctx->state[j] >> 16) & 0xff);
    hash[j * 4 + 2] = (uint8_t)((ctx->state[j] >> 8) & 0xff);
    hash[j * 4 + 3] = (uint8_t)(ctx->state[j] & 0xff);
  }
}

static void iris_hmac_sha256_raw(const uint8_t *key, size_t key_len,
                                 const uint8_t *msg, size_t msg_len,
                                 uint8_t out[32]) {
  uint8_t k_pad[64];
  uint8_t ipad[64], opad[64];
  memset(k_pad, 0, sizeof(k_pad));
  if (key_len > 64) {
    IrisSha256Ctx t;
    iris_sha256_init(&t);
    iris_sha256_update(&t, key, key_len);
    iris_sha256_final(&t, k_pad);
  } else if (key_len > 0) {
    memcpy(k_pad, key, key_len);
  }
  for (int i = 0; i < 64; i++) {
    ipad[i] = k_pad[i] ^ 0x36;
    opad[i] = k_pad[i] ^ 0x5c;
  }
  uint8_t inner[32];
  IrisSha256Ctx c1;
  iris_sha256_init(&c1);
  iris_sha256_update(&c1, ipad, 64);
  if (msg_len > 0) iris_sha256_update(&c1, msg, msg_len);
  iris_sha256_final(&c1, inner);

  IrisSha256Ctx c2;
  iris_sha256_init(&c2);
  iris_sha256_update(&c2, opad, 64);
  iris_sha256_update(&c2, inner, 32);
  iris_sha256_final(&c2, out);

  iris_secure_zero(k_pad, sizeof(k_pad));
  iris_secure_zero(ipad, sizeof(ipad));
  iris_secure_zero(opad, sizeof(opad));
  iris_secure_zero(inner, sizeof(inner));
}

char *iris_hmac_sha256(const char *key, const char *data) {
  const uint8_t *k = (const uint8_t *)(key ? key : "");
  const uint8_t *d = (const uint8_t *)(data ? data : "");
  uint8_t mac[32];
  iris_hmac_sha256_raw(k, strlen((const char *)k), d, strlen((const char *)d), mac);
  char *out = iris_crypto_hex_encode_xmalloc(mac, 32);
  iris_secure_zero(mac, sizeof(mac));
  return out;
}

int iris_hmac_sha256_verify(const char *key, const char *data, const char *sig_hex) {
  if (!sig_hex)
    return 0;
  uint8_t got[32];
  if (iris_crypto_hex_decode(sig_hex, got, 32) != 0)
    return 0;
  const uint8_t *k = (const uint8_t *)(key ? key : "");
  const uint8_t *d = (const uint8_t *)(data ? data : "");
  uint8_t expected[32];
  iris_hmac_sha256_raw(k, strlen((const char *)k), d, strlen((const char *)d), expected);
  uint8_t diff = 0;
  for (int i = 0; i < 32; i++)
    diff |= got[i] ^ expected[i];
  iris_secure_zero(expected, sizeof(expected));
  iris_secure_zero(got, sizeof(got));
  return diff == 0 ? 1 : 0;
}

char *iris_hkdf_sha256(const char *ikm, const char *salt, const char *info, int64_t out_len) {
  if (out_len <= 0 || out_len > 255 * 32)
    return iris_crypto_hex_encode_xmalloc((const uint8_t *)"", 0);
  const uint8_t *ikm_b = (const uint8_t *)(ikm ? ikm : "");
  size_t ikm_len = strlen((const char *)ikm_b);
  uint8_t zero_salt[32];
  const uint8_t *salt_b;
  size_t salt_len;
  if (!salt || salt[0] == '\0') {
    memset(zero_salt, 0, sizeof(zero_salt));
    salt_b = zero_salt;
    salt_len = 32;
  } else {
    salt_b = (const uint8_t *)salt;
    salt_len = strlen(salt);
  }
  const uint8_t *info_b = (const uint8_t *)(info ? info : "");
  size_t info_len = strlen((const char *)info_b);

  uint8_t prk[32];
  iris_hmac_sha256_raw(salt_b, salt_len, ikm_b, ikm_len, prk);

  size_t okm_len = (size_t)out_len;
  uint8_t *okm = (uint8_t *)malloc(okm_len);
  uint8_t t[32];
  size_t t_len = 0;
  size_t pos = 0;
  uint8_t counter = 1;
  uint8_t *msg_buf = (uint8_t *)malloc(32 + info_len + 1);
  while (pos < okm_len) {
    if (t_len > 0) memcpy(msg_buf, t, t_len);
    if (info_len > 0) memcpy(msg_buf + t_len, info_b, info_len);
    msg_buf[t_len + info_len] = counter++;
    iris_hmac_sha256_raw(prk, 32, msg_buf, t_len + info_len + 1, t);
    t_len = 32;
    size_t take = (okm_len - pos < 32) ? (okm_len - pos) : 32;
    memcpy(okm + pos, t, take);
    pos += take;
  }
  char *out = iris_crypto_hex_encode_xmalloc(okm, okm_len);
  iris_secure_zero(prk, sizeof(prk));
  iris_secure_zero(t, sizeof(t));
  iris_secure_zero(msg_buf, 32 + info_len + 1);
  iris_secure_zero(okm, okm_len);
  free(msg_buf);
  free(okm);
  return out;
}

/* ── ChaCha20-Poly1305 AEAD (RFC 8439) ───────────────────────────────────── */

static uint32_t iris_load32_le(const uint8_t *p) {
  return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}
static void iris_store32_le(uint8_t *p, uint32_t v) {
  p[0] = (uint8_t)(v & 0xff);
  p[1] = (uint8_t)((v >> 8) & 0xff);
  p[2] = (uint8_t)((v >> 16) & 0xff);
  p[3] = (uint8_t)((v >> 24) & 0xff);
}
static uint32_t iris_rotl32(uint32_t x, int n) { return (x << n) | (x >> (32 - n)); }

#define IRIS_CHACHA_QR(a, b, c, d) \
  a += b; d = iris_rotl32(d ^ a, 16); \
  c += d; b = iris_rotl32(b ^ c, 12); \
  a += b; d = iris_rotl32(d ^ a, 8);  \
  c += d; b = iris_rotl32(b ^ c, 7);

static void iris_chacha20_block(const uint8_t key[32], uint32_t counter, const uint8_t nonce[12], uint8_t out[64]) {
  uint32_t state[16] = {
      0x61707865u, 0x3320646eu, 0x79622d32u, 0x6b206574u,
      iris_load32_le(key),      iris_load32_le(key + 4),
      iris_load32_le(key + 8),  iris_load32_le(key + 12),
      iris_load32_le(key + 16), iris_load32_le(key + 20),
      iris_load32_le(key + 24), iris_load32_le(key + 28),
      counter,
      iris_load32_le(nonce), iris_load32_le(nonce + 4), iris_load32_le(nonce + 8)};
  uint32_t x[16];
  memcpy(x, state, sizeof(x));
  for (int i = 0; i < 10; i++) {
    IRIS_CHACHA_QR(x[0], x[4], x[8],  x[12]);
    IRIS_CHACHA_QR(x[1], x[5], x[9],  x[13]);
    IRIS_CHACHA_QR(x[2], x[6], x[10], x[14]);
    IRIS_CHACHA_QR(x[3], x[7], x[11], x[15]);
    IRIS_CHACHA_QR(x[0], x[5], x[10], x[15]);
    IRIS_CHACHA_QR(x[1], x[6], x[11], x[12]);
    IRIS_CHACHA_QR(x[2], x[7], x[8],  x[13]);
    IRIS_CHACHA_QR(x[3], x[4], x[9],  x[14]);
  }
  for (int i = 0; i < 16; i++)
    iris_store32_le(out + i * 4, x[i] + state[i]);
}

static void iris_chacha20_xor(const uint8_t key[32], uint32_t counter, const uint8_t nonce[12],
                              const uint8_t *in, uint8_t *out, size_t len) {
  uint8_t block[64];
  size_t off = 0;
  while (off < len) {
    iris_chacha20_block(key, counter++, nonce, block);
    size_t chunk = (len - off < 64) ? (len - off) : 64;
    for (size_t i = 0; i < chunk; i++)
      out[off + i] = in[off + i] ^ block[i];
    off += chunk;
  }
  iris_secure_zero(block, sizeof(block));
}

/* Poly1305 (Donna 32-bit 26-bit limb arithmetic — portable C99/C11) */
typedef struct {
  uint32_t r[5];
  uint32_t h[5];
  uint32_t pad[4];
  size_t leftover;
  uint8_t buffer[16];
  int final;
} IrisPoly1305;

static void iris_poly1305_init(IrisPoly1305 *st, const uint8_t key[32]) {
  st->r[0] = (iris_load32_le(key + 0)) & 0x3ffffffu;
  st->r[1] = (iris_load32_le(key + 3) >> 2) & 0x3ffff03u;
  st->r[2] = (iris_load32_le(key + 6) >> 4) & 0x3ffc0ffu;
  st->r[3] = (iris_load32_le(key + 9) >> 6) & 0x3f03fffu;
  st->r[4] = (iris_load32_le(key + 12) >> 8) & 0x00fffffu;
  st->h[0] = st->h[1] = st->h[2] = st->h[3] = st->h[4] = 0;
  st->pad[0] = iris_load32_le(key + 16);
  st->pad[1] = iris_load32_le(key + 20);
  st->pad[2] = iris_load32_le(key + 24);
  st->pad[3] = iris_load32_le(key + 28);
  st->leftover = 0;
  st->final = 0;
}

static void iris_poly1305_blocks(IrisPoly1305 *st, const uint8_t *m, size_t bytes) {
  const uint32_t hibit = st->final ? 0u : (1u << 24);
  uint32_t r0 = st->r[0], r1 = st->r[1], r2 = st->r[2], r3 = st->r[3], r4 = st->r[4];
  uint32_t s1 = r1 * 5, s2 = r2 * 5, s3 = r3 * 5, s4 = r4 * 5;
  uint32_t h0 = st->h[0], h1 = st->h[1], h2 = st->h[2], h3 = st->h[3], h4 = st->h[4];
  while (bytes >= 16) {
    h0 += (iris_load32_le(m + 0)) & 0x3ffffffu;
    h1 += (iris_load32_le(m + 3) >> 2) & 0x3ffffffu;
    h2 += (iris_load32_le(m + 6) >> 4) & 0x3ffffffu;
    h3 += (iris_load32_le(m + 9) >> 6) & 0x3ffffffu;
    h4 += (iris_load32_le(m + 12) >> 8) | hibit;

    uint64_t d0 = (uint64_t)h0 * r0 + (uint64_t)h1 * s4 + (uint64_t)h2 * s3 + (uint64_t)h3 * s2 + (uint64_t)h4 * s1;
    uint64_t d1 = (uint64_t)h0 * r1 + (uint64_t)h1 * r0 + (uint64_t)h2 * s4 + (uint64_t)h3 * s3 + (uint64_t)h4 * s2;
    uint64_t d2 = (uint64_t)h0 * r2 + (uint64_t)h1 * r1 + (uint64_t)h2 * r0 + (uint64_t)h3 * s4 + (uint64_t)h4 * s3;
    uint64_t d3 = (uint64_t)h0 * r3 + (uint64_t)h1 * r2 + (uint64_t)h2 * r1 + (uint64_t)h3 * r0 + (uint64_t)h4 * s4;
    uint64_t d4 = (uint64_t)h0 * r4 + (uint64_t)h1 * r3 + (uint64_t)h2 * r2 + (uint64_t)h3 * r1 + (uint64_t)h4 * r0;

    uint32_t c;
    c = (uint32_t)(d0 >> 26); h0 = (uint32_t)d0 & 0x3ffffffu; d1 += c;
    c = (uint32_t)(d1 >> 26); h1 = (uint32_t)d1 & 0x3ffffffu; d2 += c;
    c = (uint32_t)(d2 >> 26); h2 = (uint32_t)d2 & 0x3ffffffu; d3 += c;
    c = (uint32_t)(d3 >> 26); h3 = (uint32_t)d3 & 0x3ffffffu; d4 += c;
    c = (uint32_t)(d4 >> 26); h4 = (uint32_t)d4 & 0x3ffffffu; h0 += c * 5;
    c = h0 >> 26; h0 &= 0x3ffffffu; h1 += c;

    m += 16;
    bytes -= 16;
  }
  st->h[0] = h0; st->h[1] = h1; st->h[2] = h2; st->h[3] = h3; st->h[4] = h4;
}

static void iris_poly1305_update(IrisPoly1305 *st, const uint8_t *m, size_t bytes) {
  if (st->leftover) {
    size_t want = 16 - st->leftover;
    if (want > bytes) want = bytes;
    memcpy(st->buffer + st->leftover, m, want);
    bytes -= want;
    m += want;
    st->leftover += want;
    if (st->leftover < 16) return;
    iris_poly1305_blocks(st, st->buffer, 16);
    st->leftover = 0;
  }
  if (bytes >= 16) {
    size_t want = bytes & ~((size_t)15);
    iris_poly1305_blocks(st, m, want);
    m += want;
    bytes -= want;
  }
  if (bytes) {
    memcpy(st->buffer, m, bytes);
    st->leftover = bytes;
  }
}

static void iris_poly1305_finish(IrisPoly1305 *st, uint8_t mac[16]) {
  if (st->leftover) {
    size_t i = st->leftover;
    st->buffer[i++] = 1;
    while (i < 16) st->buffer[i++] = 0;
    st->final = 1;
    iris_poly1305_blocks(st, st->buffer, 16);
  }
  uint32_t h0 = st->h[0], h1 = st->h[1], h2 = st->h[2], h3 = st->h[3], h4 = st->h[4];
  uint32_t c;
  c = h1 >> 26; h1 &= 0x3ffffffu; h2 += c;
  c = h2 >> 26; h2 &= 0x3ffffffu; h3 += c;
  c = h3 >> 26; h3 &= 0x3ffffffu; h4 += c;
  c = h4 >> 26; h4 &= 0x3ffffffu; h0 += c * 5;
  c = h0 >> 26; h0 &= 0x3ffffffu; h1 += c;

  uint32_t g0 = h0 + 5; c = g0 >> 26; g0 &= 0x3ffffffu;
  uint32_t g1 = h1 + c; c = g1 >> 26; g1 &= 0x3ffffffu;
  uint32_t g2 = h2 + c; c = g2 >> 26; g2 &= 0x3ffffffu;
  uint32_t g3 = h3 + c; c = g3 >> 26; g3 &= 0x3ffffffu;
  uint32_t g4 = h4 + c - (1u << 26);

  uint32_t mask = (g4 >> 31) - 1u;
  g0 &= mask; g1 &= mask; g2 &= mask; g3 &= mask; g4 &= mask;
  mask = ~mask;
  h0 = (h0 & mask) | g0; h1 = (h1 & mask) | g1;
  h2 = (h2 & mask) | g2; h3 = (h3 & mask) | g3; h4 = (h4 & mask) | g4;

  h0 = (h0 | (h1 << 26)) & 0xffffffffu;
  h1 = ((h1 >> 6) | (h2 << 20)) & 0xffffffffu;
  h2 = ((h2 >> 12) | (h3 << 14)) & 0xffffffffu;
  h3 = ((h3 >> 18) | (h4 << 8)) & 0xffffffffu;

  uint64_t f;
  f = (uint64_t)h0 + st->pad[0];             h0 = (uint32_t)f;
  f = (uint64_t)h1 + st->pad[1] + (f >> 32); h1 = (uint32_t)f;
  f = (uint64_t)h2 + st->pad[2] + (f >> 32); h2 = (uint32_t)f;
  f = (uint64_t)h3 + st->pad[3] + (f >> 32); h3 = (uint32_t)f;

  iris_store32_le(mac + 0, h0);
  iris_store32_le(mac + 4, h1);
  iris_store32_le(mac + 8, h2);
  iris_store32_le(mac + 12, h3);
}

static void iris_aead_tag(const uint8_t poly_key[32], const uint8_t *aad, size_t aad_len,
                          const uint8_t *ct, size_t ct_len, uint8_t tag[16]) {
  static const uint8_t ZEROS[16] = {0};
  IrisPoly1305 p;
  iris_poly1305_init(&p, poly_key);
  if (aad_len > 0) iris_poly1305_update(&p, aad, aad_len);
  if (aad_len % 16 != 0) iris_poly1305_update(&p, ZEROS, 16 - (aad_len % 16));
  if (ct_len > 0) iris_poly1305_update(&p, ct, ct_len);
  if (ct_len % 16 != 0) iris_poly1305_update(&p, ZEROS, 16 - (ct_len % 16));
  uint8_t lens[16];
  uint64_t a64 = (uint64_t)aad_len, c64 = (uint64_t)ct_len;
  for (int i = 0; i < 8; i++) {
    lens[i] = (uint8_t)((a64 >> (i * 8)) & 0xff);
    lens[8 + i] = (uint8_t)((c64 >> (i * 8)) & 0xff);
  }
  iris_poly1305_update(&p, lens, 16);
  iris_poly1305_finish(&p, tag);
}

char *iris_chacha20_poly1305_seal(const char *key_hex, const char *nonce_hex,
                                  const char *aad, const char *plaintext) {
  uint8_t key[32], nonce[12], otk[64];
  if (iris_crypto_hex_decode(key_hex, key, 32) != 0 ||
      iris_crypto_hex_decode(nonce_hex, nonce, 12) != 0) {
    return iris_crypto_hex_encode_xmalloc((const uint8_t *)"", 0);
  }
  const uint8_t *pt = (const uint8_t *)(plaintext ? plaintext : "");
  size_t pt_len = strlen((const char *)pt);
  const uint8_t *aad_b = (const uint8_t *)(aad ? aad : "");
  size_t aad_len = strlen((const char *)aad_b);

  iris_chacha20_block(key, 0, nonce, otk);
  uint8_t *out = (uint8_t *)malloc(pt_len + 16);
  if (pt_len > 0)
    iris_chacha20_xor(key, 1, nonce, pt, out, pt_len);
  iris_aead_tag(otk, aad_b, aad_len, out, pt_len, out + pt_len);
  char *res = iris_crypto_hex_encode_xmalloc(out, pt_len + 16);
  iris_secure_zero(key, sizeof(key));
  iris_secure_zero(otk, sizeof(otk));
  iris_secure_zero(out, pt_len + 16);
  free(out);
  return res;
}

char *iris_chacha20_poly1305_open(const char *key_hex, const char *nonce_hex,
                                  const char *aad, const char *ct_and_tag_hex) {
  uint8_t key[32], nonce[12], otk[64];
  if (iris_crypto_hex_decode(key_hex, key, 32) != 0 ||
      iris_crypto_hex_decode(nonce_hex, nonce, 12) != 0) {
    return xstrdup("err:invalid key or nonce hex");
  }
  size_t raw_len = 0;
  uint8_t *raw = iris_crypto_hex_decode_alloc(ct_and_tag_hex, &raw_len);
  if (!raw || raw_len < 16) {
    free(raw);
    iris_secure_zero(key, sizeof(key));
    return xstrdup("err:ciphertext shorter than 16-byte tag");
  }
  size_t ct_len = raw_len - 16;
  const uint8_t *aad_b = (const uint8_t *)(aad ? aad : "");
  size_t aad_len = strlen((const char *)aad_b);

  iris_chacha20_block(key, 0, nonce, otk);
  uint8_t tag[16];
  iris_aead_tag(otk, aad_b, aad_len, raw, ct_len, tag);
  uint8_t diff = 0;
  for (int i = 0; i < 16; i++)
    diff |= tag[i] ^ raw[ct_len + i];
  if (diff != 0) {
    iris_secure_zero(key, sizeof(key));
    iris_secure_zero(otk, sizeof(otk));
    iris_secure_zero(raw, raw_len);
    free(raw);
    return xstrdup("err:authentication tag verification failed");
  }

  char *res = (char *)xmalloc(3 + ct_len + 1);
  memcpy(res, "ok:", 3);
  if (ct_len > 0)
    iris_chacha20_xor(key, 1, nonce, raw, (uint8_t *)(res + 3), ct_len);
  res[3 + ct_len] = '\0';
  iris_secure_zero(key, sizeof(key));
  iris_secure_zero(otk, sizeof(otk));
  iris_secure_zero(raw, raw_len);
  free(raw);
  return res;
}

/* ── SHA-512 (RFC 6234) + Ed25519 (RFC 8032 / TweetNaCl field arithmetic) ───── */

static uint64_t iris_rotr64(uint64_t x, int n) { return (x >> n) | (x << (64 - n)); }

static void iris_sha512_blocks(uint64_t h[8], const uint8_t *m, size_t n) {
  static const uint64_t K[80] = {
      0x428a2f98d728ae22ULL, 0x7137449123ef65cdULL, 0xb5c0fbcfec4d3b2fULL, 0xe9b5dba58189dbbcULL,
      0x3956c25bf348b538ULL, 0x59f111f1b605d019ULL, 0x923f82a4af194f9bULL, 0xab1c5ed5da6d8118ULL,
      0xd807aa98a3030242ULL, 0x12835b0145706fbeULL, 0x243185be4ee4b28cULL, 0x550c7dc3d5ffb4e2ULL,
      0x72be5d74f27b896fULL, 0x80deb1fe3b1696b1ULL, 0x9bdc06a725c71235ULL, 0xc19bf174cf692694ULL,
      0xe49b69c19ef14ad2ULL, 0xefbe4786384f25e3ULL, 0x0fc19dc68b8cd5b5ULL, 0x240ca1cc77ac9c65ULL,
      0x2de92c6f592b0275ULL, 0x4a7484aa6ea6e483ULL, 0x5cb0a9dcbd41fbd4ULL, 0x76f988da831153b5ULL,
      0x983e5152ee66dfabULL, 0xa831c66d2db43210ULL, 0xb00327c898fb213fULL, 0xbf597fc7beef0ee4ULL,
      0xc6e00bf33da88fc2ULL, 0xd5a79147930aa725ULL, 0x06ca6351e003826fULL, 0x142929670a0e6e70ULL,
      0x27b70a8546d22ffcULL, 0x2e1b21385c26c926ULL, 0x4d2c6dfc5ac42aedULL, 0x53380d139d95b3dfULL,
      0x650a73548baf63deULL, 0x766a0abb3c77b2a8ULL, 0x81c2c92e47edaee6ULL, 0x92722c851482353bULL,
      0xa2bfe8a14cf10364ULL, 0xa81a664bbc423001ULL, 0xc24b8b70d0f89791ULL, 0xc76c51a30654be30ULL,
      0xd192e819d6ef5218ULL, 0xd69906245565a910ULL, 0xf40e35855771202aULL, 0x106aa07032bbd1b8ULL,
      0x19a4c116b8d2d0c8ULL, 0x1e376c085141ab53ULL, 0x2748774cdf8eeb99ULL, 0x34b0bcb5e19b48a8ULL,
      0x391c0cb3c5c95a63ULL, 0x4ed8aa4ae3418acbULL, 0x5b9cca4f7763e373ULL, 0x682e6ff3d6b2b8a3ULL,
      0x748f82ee5defb2fcULL, 0x78a5636f43172f60ULL, 0x84c87814a1f0ab72ULL, 0x8cc702081a6439ecULL,
      0x90befffa23631e28ULL, 0xa4506cebde82bde9ULL, 0xbef9a3f7b2c67915ULL, 0xc67178f2e372532bULL,
      0xca273eceea26619cULL, 0xd186b8c721c0c207ULL, 0xeada7dd6cde0eb1eULL, 0xf57d4f7fee6ed178ULL,
      0x06f067aa72176fbaULL, 0x0a637dc5a2c898a6ULL, 0x113f9804bef90daeULL, 0x1b710b35131c471bULL,
      0x28db77f523047d84ULL, 0x32caab7b40c72493ULL, 0x3c9ebe0a15c9bebcULL, 0x431d67c49c100d4cULL,
      0x4cc5d4becb3e42b6ULL, 0x597f299cfc657e2aULL, 0x5fcb6fab3ad6faecULL, 0x6c44198c4a475817ULL};
  uint64_t w[80];
  for (size_t off = 0; off + 128 <= n; off += 128) {
    for (int i = 0; i < 16; i++) {
      uint64_t v = 0;
      for (int b = 0; b < 8; b++) v = (v << 8) | m[off + i * 8 + b];
      w[i] = v;
    }
    for (int i = 16; i < 80; i++) {
      uint64_t s0 = iris_rotr64(w[i - 15], 1) ^ iris_rotr64(w[i - 15], 8) ^ (w[i - 15] >> 7);
      uint64_t s1 = iris_rotr64(w[i - 2], 19) ^ iris_rotr64(w[i - 2], 61) ^ (w[i - 2] >> 6);
      w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint64_t a = h[0], b = h[1], c = h[2], d = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
    for (int i = 0; i < 80; i++) {
      uint64_t S1 = iris_rotr64(e, 14) ^ iris_rotr64(e, 18) ^ iris_rotr64(e, 41);
      uint64_t ch = (e & f) ^ ((~e) & g);
      uint64_t t1 = hh + S1 + ch + K[i] + w[i];
      uint64_t S0 = iris_rotr64(a, 28) ^ iris_rotr64(a, 34) ^ iris_rotr64(a, 39);
      uint64_t maj = (a & b) ^ (a & c) ^ (b & c);
      uint64_t t2 = S0 + maj;
      hh = g; g = f; f = e; e = d + t1;
      d = c; c = b; b = a; a = t1 + t2;
    }
    h[0] += a; h[1] += b; h[2] += c; h[3] += d;
    h[4] += e; h[5] += f; h[6] += g; h[7] += hh;
  }
}

static void iris_sha512(const uint8_t *msg, size_t len, uint8_t out[64]) {
  uint64_t h[8] = {
      0x6a09e667f3bcc908ULL, 0xbb67ae8584caa73bULL, 0x3c6ef372fe94f82bULL, 0xa54ff53a5f1d36f1ULL,
      0x510e527fade682d1ULL, 0x9b05688c2b3e6c1fULL, 0x1f83d9abfb41bd6bULL, 0x5be0cd19137e2179ULL};
  size_t full = len & ~((size_t)127);
  if (full > 0) iris_sha512_blocks(h, msg, full);
  uint8_t tail[256];
  size_t rem = len - full;
  memset(tail, 0, sizeof(tail));
  if (rem > 0) memcpy(tail, msg + full, rem);
  tail[rem] = 0x80;
  size_t padded = (rem < 112) ? 128 : 256;
  uint64_t bits_lo = (uint64_t)len * 8;
  uint64_t bits_hi = (uint64_t)len >> 61;
  for (int i = 0; i < 8; i++) {
    tail[padded - 1 - i] = (uint8_t)((bits_lo >> (i * 8)) & 0xff);
    tail[padded - 9 - i] = (uint8_t)((bits_hi >> (i * 8)) & 0xff);
  }
  iris_sha512_blocks(h, tail, padded);
  for (int i = 0; i < 8; i++) {
    for (int b = 0; b < 8; b++)
      out[i * 8 + b] = (uint8_t)((h[i] >> ((7 - b) * 8)) & 0xff);
  }
}

/* Ed25519 (RFC 8032) using TweetNaCl's portable 16-limb signed gf field */
typedef int64_t iris_gf[16];

static const iris_gf IRIS_GF0 = {0};
static const iris_gf IRIS_GF1 = {1};
static const iris_gf IRIS_ED_D = {0x78a3, 0x1359, 0x4dca, 0x75eb, 0xd8ab, 0x4141, 0x0a4d, 0x0070,
                                  0xe898, 0x7779, 0x4079, 0x8cc7, 0xfe73, 0x2b6f, 0x6cee, 0x5203};
static const iris_gf IRIS_ED_D2 = {0xf159, 0x26b2, 0x9b94, 0xebd6, 0xb156, 0x8283, 0x149a, 0x00e0,
                                   0xd130, 0xeef3, 0x80f2, 0x198e, 0xfce7, 0x56df, 0xd9dc, 0x2406};
static const iris_gf IRIS_ED_X = {0xd51a, 0x8f25, 0x2d60, 0xc956, 0xa7b2, 0x9525, 0xc760, 0x692c,
                                  0xdc5c, 0xfdd6, 0xe231, 0xc0a4, 0x53fe, 0xcd6e, 0x36d3, 0x2169};
static const iris_gf IRIS_ED_Y = {0x6658, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666,
                                  0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666, 0x6666};

static void iris_gf_set(iris_gf o, const iris_gf a) {
  for (int i = 0; i < 16; i++) o[i] = a[i];
}

static void iris_gf_car(iris_gf o) {
  for (int i = 0; i < 16; i++) {
    o[i] += (1LL << 16);
    int64_t c = o[i] >> 16;
    o[(i + 1) * (i < 15)] += c - 1 + 37 * (c - 1) * (i == 15);
    o[i] -= c << 16;
  }
}

static void iris_gf_sel(iris_gf p, iris_gf q, int b) {
  int64_t c = ~(int64_t)(b - 1);
  for (int i = 0; i < 16; i++) {
    int64_t t = c & (p[i] ^ q[i]);
    p[i] ^= t;
    q[i] ^= t;
  }
}

static void iris_gf_pack(uint8_t o[32], const iris_gf n) {
  iris_gf m, t;
  iris_gf_set(t, n);
  iris_gf_car(t);
  iris_gf_car(t);
  iris_gf_car(t);
  for (int j = 0; j < 2; j++) {
    m[0] = t[0] - 0xffed;
    for (int i = 1; i < 15; i++) {
      m[i] = t[i] - 0xffff - ((m[i - 1] >> 16) & 1);
      m[i - 1] &= 0xffff;
    }
    m[15] = t[15] - 0x7fff - ((m[14] >> 16) & 1);
    int b = (int)((m[15] >> 16) & 1);
    m[14] &= 0xffff;
    iris_gf_sel(t, m, 1 - b);
  }
  for (int i = 0; i < 16; i++) {
    o[2 * i] = (uint8_t)(t[i] & 0xff);
    o[2 * i + 1] = (uint8_t)(t[i] >> 8);
  }
}

static void iris_gf_unpack(iris_gf o, const uint8_t n[32]) {
  for (int i = 0; i < 16; i++)
    o[i] = (int64_t)n[2 * i] + ((int64_t)n[2 * i + 1] << 8);
  o[15] &= 0x7fff;
}

static void iris_gf_add(iris_gf o, const iris_gf a, const iris_gf b) {
  for (int i = 0; i < 16; i++) o[i] = a[i] + b[i];
}
static void iris_gf_sub(iris_gf o, const iris_gf a, const iris_gf b) {
  for (int i = 0; i < 16; i++) o[i] = a[i] - b[i];
}
static void iris_gf_mul(iris_gf o, const iris_gf a, const iris_gf b) {
  int64_t t[31];
  for (int i = 0; i < 31; i++) t[i] = 0;
  for (int i = 0; i < 16; i++)
    for (int j = 0; j < 16; j++)
      t[i + j] += a[i] * b[j];
  for (int i = 0; i < 15; i++) t[i] += 38 * t[i + 16];
  for (int i = 0; i < 16; i++) o[i] = t[i];
  iris_gf_car(o);
  iris_gf_car(o);
}
static void iris_gf_sq(iris_gf o, const iris_gf a) { iris_gf_mul(o, a, a); }

static void iris_gf_inv(iris_gf o, const iris_gf i) {
  iris_gf c;
  iris_gf_set(c, i);
  for (int a = 253; a >= 0; a--) {
    iris_gf_sq(c, c);
    if (a != 2 && a != 4) iris_gf_mul(c, c, i);
  }
  iris_gf_set(o, c);
}

static void iris_gf_pow2523(iris_gf o, const iris_gf i) {
  iris_gf c;
  iris_gf_set(c, i);
  for (int a = 250; a >= 0; a--) {
    iris_gf_sq(c, c);
    if (a != 1) iris_gf_mul(c, c, i);
  }
  iris_gf_set(o, c);
}

static int iris_gf_neq(const iris_gf a, const iris_gf b) {
  uint8_t c[32], d[32];
  iris_gf_pack(c, a);
  iris_gf_pack(d, b);
  uint32_t x = 0;
  for (int i = 0; i < 32; i++) x |= (uint32_t)(c[i] ^ d[i]);
  return x != 0;
}

static uint8_t iris_gf_par(const iris_gf a) {
  uint8_t d[32];
  iris_gf_pack(d, a);
  return d[0] & 1;
}

static void iris_ed_add(iris_gf p[4], iris_gf q[4]) {
  iris_gf a, b, c, d, e, f, g, h, t;
  iris_gf_sub(a, p[1], p[0]);
  iris_gf_sub(t, q[1], q[0]);
  iris_gf_mul(a, a, t);
  iris_gf_add(b, p[0], p[1]);
  iris_gf_add(t, q[0], q[1]);
  iris_gf_mul(b, b, t);
  iris_gf_mul(c, p[3], q[3]);
  iris_gf_mul(c, c, IRIS_ED_D2);
  iris_gf_mul(d, p[2], q[2]);
  iris_gf_add(d, d, d);
  iris_gf_sub(e, b, a);
  iris_gf_sub(f, d, c);
  iris_gf_add(g, d, c);
  iris_gf_add(h, b, a);
  iris_gf_mul(p[0], e, f);
  iris_gf_mul(p[1], h, g);
  iris_gf_mul(p[2], g, f);
  iris_gf_mul(p[3], e, h);
}

static void iris_ed_cswap(iris_gf p[4], iris_gf q[4], uint8_t b) {
  for (int i = 0; i < 4; i++) iris_gf_sel(p[i], q[i], b);
}

static void iris_ed_pack(uint8_t r[32], iris_gf p[4]) {
  iris_gf tx, ty, zi;
  iris_gf_inv(zi, p[2]);
  iris_gf_mul(tx, p[0], zi);
  iris_gf_mul(ty, p[1], zi);
  iris_gf_pack(r, ty);
  r[31] ^= iris_gf_par(tx) << 7;
}

static void iris_ed_scalarmult(iris_gf p[4], iris_gf q[4], const uint8_t s[32]) {
  iris_gf_set(p[0], IRIS_GF0);
  iris_gf_set(p[1], IRIS_GF1);
  iris_gf_set(p[2], IRIS_GF1);
  iris_gf_set(p[3], IRIS_GF0);
  for (int i = 255; i >= 0; --i) {
    uint8_t b = (s[i / 8] >> (i & 7)) & 1;
    iris_ed_cswap(p, q, b);
    iris_ed_add(q, p);
    iris_ed_add(p, p);
    iris_ed_cswap(p, q, b);
  }
}

static void iris_ed_scalarbase(iris_gf p[4], const uint8_t s[32]) {
  iris_gf q[4];
  iris_gf_set(q[0], IRIS_ED_X);
  iris_gf_set(q[1], IRIS_ED_Y);
  iris_gf_set(q[2], IRIS_GF1);
  iris_gf_mul(q[3], IRIS_ED_X, IRIS_ED_Y);
  iris_ed_scalarmult(p, q, s);
}

static int iris_ed_unpackneg(iris_gf r[4], const uint8_t p[32]) {
  static const uint8_t INV[16] = {0}; /* unused */
  (void)INV;
  iris_gf t, chk, num, den, den2, den4, den6;
  iris_gf_set(r[2], IRIS_GF1);
  iris_gf_unpack(r[1], p);
  iris_gf_sq(num, r[1]);
  iris_gf_mul(den, num, IRIS_ED_D);
  iris_gf_sub(num, num, r[2]);
  iris_gf_add(den, r[2], den);
  iris_gf_sq(den2, den);
  iris_gf_sq(den4, den2);
  iris_gf_mul(den6, den4, den2);
  iris_gf_mul(t, den6, num);
  iris_gf_mul(t, t, den);
  iris_gf_pow2523(t, t);
  iris_gf_mul(t, t, num);
  iris_gf_mul(t, t, den);
  iris_gf_mul(t, t, den);
  iris_gf_mul(r[0], t, den);
  iris_gf_sq(chk, r[0]);
  iris_gf_mul(chk, chk, den);
  if (iris_gf_neq(chk, num)) {
    static const iris_gf SQRT_M1 = {0xa0b0, 0x4a0e, 0x1b27, 0xc4ee, 0xe478, 0xad2f, 0x1806, 0x2f43,
                                    0xd7a7, 0x3dfb, 0x0099, 0x2b4d, 0xdf0b, 0x4fc1, 0x2480, 0x2b83};
    iris_gf_mul(r[0], r[0], SQRT_M1);
  }
  iris_gf_sq(chk, r[0]);
  iris_gf_mul(chk, chk, den);
  if (iris_gf_neq(chk, num)) return -1;
  if (iris_gf_par(r[0]) == (p[31] >> 7))
    iris_gf_sub(r[0], IRIS_GF0, r[0]);
  iris_gf_mul(r[3], r[0], r[1]);
  return 0;
}

static void iris_ed_modL(uint8_t r[32], int64_t x[64]) {
  static const uint8_t L[32] = {
      0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10};
  int64_t carry;
  for (int i = 63; i >= 32; --i) {
    carry = 0;
    int j;
    for (j = i - 32; j < i - 12; ++j) {
      x[j] += carry - 16 * x[i] * (int64_t)L[j - (i - 32)];
      carry = (x[j] + 128) >> 8;
      x[j] -= carry << 8;
    }
    x[j] += carry;
    x[i] = 0;
  }
  carry = 0;
  for (int j = 0; j < 32; j++) {
    x[j] += carry - (x[31] >> 4) * (int64_t)L[j];
    carry = x[j] >> 8;
    x[j] &= 255;
  }
  for (int j = 0; j < 32; j++) x[j] -= carry * (int64_t)L[j];
  for (int i = 0; i < 32; i++) {
    x[i + 1] += x[i] >> 8;
    r[i] = (uint8_t)(x[i] & 255);
  }
}

static void iris_ed_reduce(uint8_t r[64]) {
  int64_t x[64];
  for (int i = 0; i < 64; i++) x[i] = r[i];
  iris_ed_modL(r, x);
}

static void iris_ed_pubkey_from_seed(const uint8_t seed[32], uint8_t pk[32], uint8_t az[64]) {
  iris_sha512(seed, 32, az);
  az[0] &= 248;
  az[31] &= 127;
  az[31] |= 64;
  iris_gf p[4];
  iris_ed_scalarbase(p, az);
  iris_ed_pack(pk, p);
}

char *iris_ed25519_keypair(void) {
  uint8_t seed[32], pk[32], az[64];
  iris_crypto_random_or_stop(seed, 32);
  iris_ed_pubkey_from_seed(seed, pk, az);
  char *out = (char *)xmalloc(64 + 1 + 64 + 1);
  iris_crypto_hex_encode_into(pk, 32, out);
  out[64] = ':';
  iris_crypto_hex_encode_into(seed, 32, out + 65);
  iris_secure_zero(seed, sizeof(seed));
  iris_secure_zero(az, sizeof(az));
  return out;
}

char *iris_ed25519_sign(const char *seed_hex, const char *message) {
  uint8_t seed[32], pk[32], az[64], hram[64], r_scalar[64];
  if (iris_crypto_hex_decode(seed_hex, seed, 32) != 0)
    return xstrdup("");
  iris_ed_pubkey_from_seed(seed, pk, az);

  const uint8_t *m = (const uint8_t *)(message ? message : "");
  size_t mlen = strlen((const char *)m);
  uint8_t *tmp = (uint8_t *)malloc(64 + mlen);
  memcpy(tmp + 32, az + 32, 32);
  if (mlen > 0) memcpy(tmp + 64, m, mlen);
  iris_sha512(tmp + 32, 32 + mlen, r_scalar);
  iris_ed_reduce(r_scalar);

  iris_gf R[4];
  iris_ed_scalarbase(R, r_scalar);
  uint8_t sig[64];
  iris_ed_pack(sig, R);

  memcpy(tmp, sig, 32);
  memcpy(tmp + 32, pk, 32);
  if (mlen > 0) memcpy(tmp + 64, m, mlen);
  iris_sha512(tmp, 64 + mlen, hram);
  iris_ed_reduce(hram);

  int64_t x[64];
  for (int i = 0; i < 32; i++) x[i] = (int64_t)r_scalar[i];
  for (int i = 32; i < 64; i++) x[i] = 0;
  for (int i = 0; i < 32; i++)
    for (int j = 0; j < 32; j++)
      x[i + j] += (int64_t)hram[i] * (int64_t)az[j];
  iris_ed_modL(sig + 32, x);

  char *out = iris_crypto_hex_encode_xmalloc(sig, 64);
  iris_secure_zero(seed, sizeof(seed));
  iris_secure_zero(az, sizeof(az));
  iris_secure_zero(tmp, 64 + mlen);
  free(tmp);
  return out;
}

int iris_ed25519_verify(const char *pub_hex, const char *message, const char *sig_hex) {
  uint8_t pk[32], sig[64], h[64];
  if (iris_crypto_hex_decode(pub_hex, pk, 32) != 0 ||
      iris_crypto_hex_decode(sig_hex, sig, 64) != 0)
    return 0;
  /* Canonical S < L check (reject malleable high-S signatures, RFC 8032 / ed25519-dalek match) */
  static const uint8_t L[32] = {
      0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10};
  int lt = 0;
  for (int i = 31; i >= 0; --i) {
    if (sig[32 + i] < L[i]) { lt = 1; break; }
    if (sig[32 + i] > L[i]) return 0;
  }
  if (!lt) return 0;

  iris_gf p[4], q[4];
  if (iris_ed_unpackneg(q, pk) != 0)
    return 0;

  const uint8_t *m = (const uint8_t *)(message ? message : "");
  size_t mlen = strlen((const char *)m);
  uint8_t *tmp = (uint8_t *)malloc(64 + mlen);
  memcpy(tmp, sig, 32);
  memcpy(tmp + 32, pk, 32);
  if (mlen > 0) memcpy(tmp + 64, m, mlen);
  iris_sha512(tmp, 64 + mlen, h);
  free(tmp);
  iris_ed_reduce(h);

  iris_ed_scalarmult(p, q, h);
  iris_ed_scalarbase(q, sig + 32);
  iris_ed_add(p, q);
  uint8_t check[32];
  iris_ed_pack(check, p);
  uint8_t diff = 0;
  for (int i = 0; i < 32; i++)
    diff |= check[i] ^ sig[i];
  return diff == 0 ? 1 : 0;
}

#endif /* IRIS_CRYPTO_ED25519_H */
