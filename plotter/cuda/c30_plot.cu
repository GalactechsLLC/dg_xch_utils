// CUDA forward tables for k32 Gigahorse 3 levels C29–C33.
// The Rust front end handles keys, entropy coding, verification and publication.
#include "c30_memory.hpp"
#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cub/cub.cuh>
#include <cuda_runtime.h>
#include <filesystem>
#include <fstream>
#include <memory>
#include <stdexcept>
#include <string>
#include <vector>
#ifdef _WIN32
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <intrin.h>
#include <io.h>
#include <windows.h>
#include <psapi.h>
#include <fcntl.h>
#else
#include <fcntl.h>
#include <sys/resource.h>
#include <sys/vfs.h>
#include <unistd.h>
#endif
#define GH_PRIMITIVES_ONLY
#include "../../proof_of_space/pos1/src/gigahorse_gpu/kernel.inc"

using U64 = unsigned long long;
namespace fs = std::filesystem;
constexpr uint BC = 15113;
constexpr uint PARTS = 256;
constexpr uint SHIFT = 30;
constexpr uint STRIDE[] = {0, 4, 6, 10, 14, 21, 12, 4};
fs::path fast_scratch;
fs::path secondary_scratch;
uint primary_partitions = 128;
std::unique_ptr<c30::Store> ram_store;
bool stream_bitmaps = false;
U64 stream_f7_count = 0;

bool compact_path(const fs::path &path, uint &table, uint &partition) {
  auto name = path.filename().string();
  int used = 0;
  if (std::sscanf(name.c_str(), "f5-sorted-%u.bin%n", &partition, &used) == 1 &&
      used == int(name.size())) {
    table = 8;
    return partition < PARTS;
  }
  used = 0;
  return std::sscanf(name.c_str(), "f%u-%u.bin%n", &table, &partition, &used) ==
             2 &&
         used == int(name.size()) && table >= 1 && table <= 7 &&
         partition < PARTS;
}

void ck(cudaError_t status) {
  if (status != cudaSuccess)
    throw std::runtime_error(cudaGetErrorString(status));
}
void synced() {
  ck(cudaGetLastError());
  ck(cudaDeviceSynchronize());
}
template <class T> struct Gpu {
  T *p = nullptr;
  size_t size;
  explicit Gpu(size_t n) : size(n) {
    if (n)
      ck(cudaMalloc(&p, n * sizeof(T)));
  }
  ~Gpu() {
    if (p)
      cudaFree(p);
  }
  Gpu(const Gpu &) = delete;
  void zero() { ck(cudaMemset(p, 0, size * sizeof(T))); }
  void put(const T *v, size_t n) {
    if (n > size)
      throw std::runtime_error("GPU upload bounds");
    ck(cudaMemcpy(p, v, n * sizeof(T), cudaMemcpyHostToDevice));
  }
  void get(T *v, size_t n) const {
    if (n > size)
      throw std::runtime_error("GPU download bounds");
    ck(cudaMemcpy(v, p, n * sizeof(T), cudaMemcpyDeviceToHost));
  }
};
__host__ __device__ U64 yof(const uint *row) {
  return U64(row[0]) | U64(row[1]) << 32;
}
__device__ void put64(uint *row, U64 value) {
  row[0] = uint(value);
  row[1] = uint(value >> 32);
}

__global__ void generate(KernelParameters config, uint start, uint blocks,
                         uint *rows) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= blocks)
    return;
  uint values[16];
  chacha(config, start + i, values);
  for (uint j = 0; j < 16; ++j) {
    uint x = (start + i) * 16 + j;
    uint *row = rows + (size_t(i) * 16 + j) * 4;
    put64(row, U64(values[j]) << 6 | (x >> 26));
    row[2] = x;
    row[3] = x;
  }
}
__global__ void sort_keys(const uint *rows, uint stride, uint n, U64 *keys,
                          uint *indices, bool final) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i < n) {
    keys[i] = final ? U64(rows[size_t(i) * stride]) << 6
                    : yof(rows + size_t(i) * stride);
    indices[i] = i;
  }
}
__global__ void gather(const uint *rows, uint *out, const uint *indices,
                       uint stride, uint n) {
  size_t i = size_t(blockIdx.x) * blockDim.x + threadIdx.x;
  if (i < size_t(n) * stride)
    out[i] = rows[size_t(indices[i / stride]) * stride + i % stride];
}
std::unique_ptr<Gpu<uint>> sorted(const Gpu<uint> &rows, uint stride, uint n,
                                  bool final = false,
                                  bool partition_only = false) {
  auto result = std::make_unique<Gpu<uint>>(size_t(n) * stride);
  if (!n)
    return result;
  Gpu<U64> keys(n), keys_out(n);
  Gpu<uint> indices(n), indices_out(n);
  sort_keys<<<(n + 255) / 256, 256>>>(rows.p, stride, n, keys.p, indices.p,
                                      final);
  size_t bytes = 0;
  // Transposed outputs only need contiguous partitions. The next phase
  // performs the full ordering after all producers have contributed.
  int first_bit = partition_only ? SHIFT : 0;
  ck(cub::DeviceRadixSort::SortPairs(nullptr, bytes, keys.p, keys_out.p,
                                     indices.p, indices_out.p, n, first_bit,
                                     38));
  Gpu<unsigned char> temp(bytes);
  ck(cub::DeviceRadixSort::SortPairs(temp.p, bytes, keys.p, keys_out.p,
                                     indices.p, indices_out.p, n, first_bit,
                                     38));
  gather<<<(size_t(n) * stride + 255) / 256, 256>>>(rows.p, result->p,
                                                    indices_out.p, stride, n);
  synced();
  return result;
}
__global__ void boundaries(const uint *rows, uint stride, uint n, uint base,
                           uint *begin, uint *end) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= n)
    return;
  uint b = uint(yof(rows + size_t(i) * stride) / BC);
  if (i == 0 || yof(rows + size_t(i - 1) * stride) / BC != b)
    begin[b - base] = i;
  if (i + 1 == n || yof(rows + size_t(i + 1) * stride) / BC != b)
    end[b - base] = i + 1;
}
__device__ void fx(const uint *left, const uint *right, uint table,
                   uint *result) {
  uint words = table == 2   ? 1
               : table == 3 ? 2
               : table == 6 ? 3
               : table == 7 ? 2
                            : 4;
  U64 y = yof(left);
  uint message[16] = {};
  for (uint i = 0; i < 5; ++i)
    message[i / 4] |= uint((y << 2) >> ((4 - i) * 8) & 255) << ((i % 4) * 8);
  for (uint i = 0; i < words * 8; ++i) {
    uint source =
        i < words * 4 ? left[2 + i / 4] : right[2 + (i - words * 4) / 4];
    uint byte = (source >> ((3 - i % 4) * 8)) & 255;
    uint offset = i + 4;
    message[offset / 4] |= (byte >> 6) << ((offset % 4) * 8);
    ++offset;
    message[offset / 4] |= ((byte << 2) & 255) << ((offset % 4) * 8);
  }
  uint hash[8];
  blake(message, 5 + words * 8, hash);
  result[0] = (hash[0] << 6) | (hash[1] >> 26);
  result[1] = hash[0] >> 26;
  if (table < 4) {
    for (uint i = 0; i < words; ++i) {
      result[2 + i] = left[2 + i];
      result[2 + words + i] = right[2 + i];
    }
  } else {
    uint count = table == 4 ? 4 : table == 5 ? 3 : table == 6 ? 2 : 0;
    for (uint i = 0; i < count; ++i)
      result[2 + i] = (hash[1 + i] << 6) | (hash[2 + i] >> 26);
  }
}
__device__ void packed_put(unsigned char *p, U64 value, uint bytes) {
  for (uint j = 0; j < bytes; ++j)
    p[j] = static_cast<unsigned char>(value >> (8 * j));
}
__global__ void pack_compact_rows(const uint *rows, uint stride, uint table,
                                  uint n, unsigned char *packed, uint width,
                                  uint *starts, uint *error) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= n)
    return;
  const uint *r = rows + size_t(i) * stride;
  unsigned char *p = packed + size_t(i) * width;
  for (uint j = 0; j < width; ++j)
    p[j] = 0;
  U64 y = yof(r);
  uint partition = table == 7 ? r[0] >> 24 : uint(y >> 30);
  if (partition >= PARTS) {
    atomicExch(error, 1);
    return;
  }
  if (starts &&
      (!i || partition !=
                 (table == 7 ? rows[size_t(i - 1) * stride] >> 24
                             : uint(yof(rows + size_t(i - 1) * stride) >> 30))))
    starts[partition] = i;
  if (table == 7) {
    U64 point = yof(r + 2);
    if (r[1] > 3 || point >= (1ull << c30::pointer_bits)) {
      atomicExch(error, 2);
      return;
    }
    packed_put(p, r[0], c30::f7_y_bytes);
    packed_put(p + c30::f7_y_bytes, point | U64(r[1]) << c30::pointer_bits, c30::f7_point_bytes);
    return;
  }
  packed_put(p, y & ((1ull << 30) - 1), 4);
  if (table <= 5 || table == 8) {
    uint meta = table == 8   ? 0
                : table == 1 ? 1
                : table == 2 ? 2
                : table == 5 ? 3
                             : 4;
    for (uint j = 0; j < meta; ++j)
      packed_put(p + 4 + j * 4, r[2 + j], 4);
    uint prefixes = table == 8 ? 8 : table == 1 ? 0 : 1u << (table - 2);
    uint offset = table <= 3 ? 2 + meta + (1u << (table - 1)) : 2 + meta;
    unsigned char *bits = p + 4 + meta * 4;
    for (uint j = 0; j < prefixes; ++j) {
      if (r[offset + j] >= (1u << 19)) {
        atomicExch(error, 3);
        return;
      }
      U64 value = U64(r[offset + j]) << ((j * 19) % 8);
      uint start = j * 19 / 8, bytes = (19 + (j * 19) % 8 + 7) / 8;
      for (uint b = 0; b < bytes; ++b)
        bits[start + b] |= static_cast<unsigned char>(value >> (b * 8));
    }
    if (table == 4 || table == 5)
      packed_put(bits + (prefixes * 19 + 7) / 8, r[offset + prefixes], 4);
  } else {
    U64 a = yof(r + 4), b = yof(r + 6);
    if (a >= (1ull << 33) || b >= (1ull << 33) || r[8] >= (1u << c30::bucket_bits) ||
        r[10] > 1 || r[11]) {
      atomicExch(error, 4);
      return;
    }
    packed_put(p + 4, r[2], 4);
    packed_put(p + 8, r[3], 4);
    packed_put(p + 12, a | U64(r[10]) << 33, 5);
    packed_put(p + 17, b, 5);
    packed_put(p + 22, r[8], 3);
    p[3] |= static_cast<unsigned char>((r[9] >> 30) << 6);
    if constexpr (c30::level == 30) {
      packed_put(p + 25, r[9] & 0xffffff, 3);
      p[21] |= static_cast<unsigned char>(((r[9] >> 24) & 63) << 1);
    } else {
      packed_put(p + 25, r[9] & 0xffff, 2);
      p[24] |= static_cast<unsigned char>(((r[9] >> 16) & 1) << 7);
      p[21] |= static_cast<unsigned char>(((r[9] >> 17) & 127) << 1);
      p[16] |= static_cast<unsigned char>(((r[9] >> 24) & 63) << 2);
    }
  }
}

__device__ U64 packed_get(const unsigned char *p, uint bytes) {
  U64 v = 0;
  for (uint i = 0; i < bytes; ++i)
    v |= U64(p[i]) << (i * 8);
  return v;
}
__global__ void unpack_compact_rows(const unsigned char *packed, uint width,
                                    uint table, uint partition, uint n,
                                    uint *rows, uint stride) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= n)
    return;
  const unsigned char *p = packed + size_t(i) * width;
  uint *r = rows + size_t(i) * stride;
  if (table == 7) {
    r[0] = uint(packed_get(p, c30::f7_y_bytes)) | (c30::f7_y_bytes == 3 ? partition << 24 : 0);
    U64 v = packed_get(p + c30::f7_y_bytes, c30::f7_point_bytes);
    r[1] = uint(v >> c30::pointer_bits);
    put64(r + 2, v & ((1ull << c30::pointer_bits) - 1));
    return;
  }
  put64(r, (packed_get(p, 4) & ((1ull << 30) - 1)) | U64(partition) << 30);
  if (table <= 5 || table == 8) {
    uint meta = table == 8   ? 0
                : table == 1 ? 1
                : table == 2 ? 2
                : table == 5 ? 3
                             : 4;
    for (uint j = 0; j < meta; ++j)
      r[2 + j] = uint(packed_get(p + 4 + j * 4, 4));
    uint prefixes = table == 8 ? 8 : table == 1 ? 0 : 1u << (table - 2);
    uint offset = table <= 3 ? 2 + meta + (1u << (table - 1)) : 2 + meta;
    const unsigned char *bits = p + 4 + meta * 4;
    for (uint j = 0; j < prefixes; ++j) {
      uint start = j * 19 / 8, bytes = (19 + (j * 19) % 8 + 7) / 8;
      r[offset + j] = uint((packed_get(bits + start, bytes) >> ((j * 19) % 8)) &
                           ((1u << 19) - 1));
    }
    if (table == 4 || table == 5)
      r[offset + prefixes] =
          uint(packed_get(bits + (prefixes * 19 + 7) / 8, 4));
    if (table == 1)
      r[3] = r[2];
    if (table == 2) {
      r[4] = min(r[2], r[3]);
      r[5] = max(r[2], r[3]);
    }
    if (table == 3) {
      uint a = min(r[2], r[3]), b = max(r[2], r[3]);
      uint c = min(r[4], r[5]), d = max(r[4], r[5]);
      bool swap = b > d || (b == d && a > c);
      r[6] = swap ? c : a;
      r[7] = swap ? d : b;
      r[8] = swap ? a : c;
      r[9] = swap ? b : d;
    }
  } else {
    r[2] = uint(packed_get(p + 4, 4));
    r[3] = uint(packed_get(p + 8, 4));
    U64 a = packed_get(p + 12, 5),
        b = packed_get(p + 17, 5) & ((1ull << 33) - 1);
    put64(r + 4, a & ((1ull << 33) - 1));
    put64(r + 6, b);
    r[8] = uint(packed_get(p + 22, 3));
    if constexpr (c30::level != 30)
      r[8] &= (1u << c30::bucket_bits) - 1;
    if constexpr (c30::level == 30) {
      r[9] = uint(packed_get(p + 25, 3)) | uint((p[21] >> 1) & 63) << 24 |
             uint(p[3] >> 6) << 30;
    } else {
      r[9] = uint(packed_get(p + 25, 2)) | uint(p[24] >> 7) << 16 |
             uint(p[21] >> 1) << 17 | uint(p[16] >> 2) << 24 |
             uint(p[3] >> 6) << 30;
    }
    r[10] = uint((a >> 33) & 1);
    r[11] = 0;
  }
}
__global__ void find_tail(const uint *rows, uint stride, uint n, uint bucket,
                          uint *tail) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i < n && yof(rows + size_t(i) * stride) / BC == bucket)
    atomicMin(tail, i);
}
__global__ void archive_fifth(const uint *rows, uint stride, uint offset,
                              uint n, uint *archive) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= n)
    return;
  const uint *r = rows + size_t(i + offset) * stride;
  uint *a = archive + size_t(i) * 10;
  a[0] = r[0];
  a[1] = r[1];
  for (uint j = 0; j < 8; ++j)
    a[2 + j] = r[5 + j];
}

struct Tie {
  uint index;
  uint pad;
  U64 ids[4];
};
__global__ void fx_vectors(uint *output) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= 6 * 128)
    return;
  uint table = 2 + i / 128, sample = i % 128;
  uint left[6] = {}, right[6] = {};
  put64(left, (U64(sample) * 0x9e3779b9ull) & ((1ull << 38) - 1));
  for (uint j = 0; j < 4; ++j) {
    left[2 + j] = 0x01234567u + sample * 97 + j * 0x1020304u;
    right[2 + j] = 0xfedcba98u - sample * 101 - j * 0x1020304u;
  }
  uint result[6] = {};
  fx(left, right, table, result);
  for (uint j = 0; j < 6; ++j)
    output[i * 6 + j] = result[j];
}
__device__ __forceinline__ void
emit_match(const uint *left, const uint *right, uint li, uint ri, uint table,
           uint *out, uint out_stride, uint capacity, uint *status,
           U64 global_base, uint *used, Tie *ties, uint tie_capacity,
           bool compact) {
  if (table == 7) {
    uint high = max(left[8], right[8]);
    uint low = min(left[8], right[8]);
    U64 point = high == low ? U64(high + 2) * (high + 1) / 2
                            : U64(high + 1) * high / 2 + low + 1;
    // The 41-bit line point cannot represent the uppermost corner of
    // the triangular bucket domain. Omit those pairs before indexing.
    if (point >= (1ull << (c30::pointer_bits - 1)))
      return;
  }
  uint slot = atomicAdd(status, 1);
  if (slot >= capacity) {
    atomicExch(status + 1, 1);
    return;
  }
  uint *dst = out + size_t(slot) * out_stride;
  uint evaluated[6] = {};
  fx(left, right, table, evaluated);
  if (table <= 5) {
    uint meta = table == 2 ? 2 : table == 3 || table == 4 ? 4 : 3;
    for (uint j = 0; j < 2 + meta; ++j)
      dst[j] = evaluated[j];
    if (compact && table >= 4) {
      uint prefixes = 1u << (table - 3);
      uint source = table == 4 ? 10 : 6;
      for (uint j = 0; j < prefixes; ++j) {
        dst[2 + meta + j] = left[source + j];
        dst[2 + meta + prefixes + j] = right[source + j];
      }
      dst[2 + meta + 2 * prefixes] =
          table == 4 ? max(left[9], right[9]) : max(left[10], right[10]);
    } else {
      uint count = 1u << (table - 2);
      uint input_meta = table == 2 ? 1 : table == 3 ? 2 : 4;
      const uint *a = left + 2 + input_meta;
      const uint *b = right + 2 + input_meta;
      bool swap = false;
      for (int j = int(count) - 1; j >= 0; --j)
        if (a[j] != b[j]) {
          swap = a[j] > b[j];
          break;
        }
      for (uint j = 0; j < count; ++j) {
        dst[2 + meta + j] = swap ? b[j] : a[j];
        dst[2 + meta + count + j] = swap ? a[j] : b[j];
      }
      if (compact && table == 2)
        dst[6] = uint(min(yof(left), yof(right)) >> 19);
      if (compact && table == 3) {
        dst[10] = left[6];
        dst[11] = right[6];
      }
    }
  } else if (table == 6) {
    for (uint j = 0; j < 4; ++j)
      dst[j] = evaluated[j];
    const uint *a = left + 5;
    const uint *b = right + 5;
    bool swap = compact ? left[13] > right[13] : false;
    if (!compact) {
      for (int j = 15; j >= 0; --j)
        if (a[j] != b[j]) {
          swap = a[j] > b[j];
          break;
        }
    } else if (left[13] == right[13]) {
      uint t = atomicAdd(status + 2, 1);
      if (t >= tie_capacity) {
        atomicExch(status + 1, 2);
        return;
      }
      ties[t].index = slot;
      ties[t].ids[0] = global_base + li;
      ties[t].ids[1] = global_base + ri;
    }
    put64(dst + 4, global_base + (swap ? ri : li));
    put64(dst + 6, global_base + (swap ? li : ri));
    dst[8] = uint(yof(left) >> c30::bucket_shift);
    dst[9] = compact ? max(left[13], right[13]) : max(a[15], b[15]);
    dst[10] = uint(yof(right) >> c30::bucket_shift) != dst[8];
    dst[11] = 0;
  } else {
    uint a = left[8], b = right[8];
    bool high_left = a >= b;
    uint high = high_left ? a : b, low = high_left ? b : a;
    U64 point = U64(high + 1) * high / 2 + low + 1;
    // Equal buckets use the zero-remainder representation understood by
    // GH3.
    if (high == low)
      point = U64(high + 2) * (high + 1) / 2;
    bool swap = left[9] > right[9];
    uint high_side = high_left ? uint(swap) : uint(!swap);
    dst[0] = uint(yof(evaluated) >> 6);
    dst[1] = (high_left ? left[10] : right[10]) |
             ((high_left ? right[10] : left[10]) << 1);
    put64(dst + 2, (point << 1) | (1 - high_side));
    U64 ids[4] = {yof(left + 4), yof(left + 6), yof(right + 4), yof(right + 6)};
    if (slot < 2) {
      ties[tie_capacity + slot].index = dst[0];
      for (uint j = 0; j < 4; ++j)
        ties[tie_capacity + slot].ids[j] = ids[j];
    }
    for (uint j = 0; j < 4; ++j)
      atomicOr(used + (ids[j] >> 5), 1u << (ids[j] & 31));
    if (left[9] == right[9]) {
      uint t = atomicAdd(status + 2, 1);
      if (t >= tie_capacity) {
        atomicExch(status + 1, 2);
        return;
      }
      ties[t].index = slot;
      ties[t].pad = uint(high_left);
      for (uint j = 0; j < 4; ++j)
        ties[t].ids[j] = ids[j];
    }
  }
}
__global__ void match_rows(const uint *rows, uint stride, uint table, uint base,
                           uint groups, const uint *begin, const uint *end,
                           uint *out, uint out_stride, uint capacity,
                           uint *status, U64 global_base, uint *used, Tie *ties,
                           uint tie_capacity, bool compact = false,
                           const uint *bucket_ids = nullptr,
                           bool hashed = true) {
  uint group = blockIdx.x;
  if (group + 1 >= groups || begin[group] == 0xffffffffu ||
      begin[group + 1] == 0xffffffffu)
    return;
  uint bucket = bucket_ids ? bucket_ids[group] : base + group;
  if (bucket_ids && bucket_ids[group + 1] != bucket + 1)
    return;
  uint parity = bucket & 1;
  uint first = begin[group + 1], count = end[group + 1] - first;
  bool indexed = hashed && count >= 64 && count <= 1024;
  __shared__ uint heads[512], next[1024], remainders[1024];
  if (indexed) {
    for (uint j = threadIdx.x; j < 512; j += blockDim.x)
      heads[j] = 0xffffffffu;
    __syncthreads();
    for (uint j = threadIdx.x; j < count; j += blockDim.x) {
      uint remainder = uint(yof(rows + size_t(first + j) * stride) % BC);
      remainders[j] = remainder;
      next[j] = atomicExch(heads + (remainder & 511), j);
    }
    __syncthreads();
  }
  for (uint li = begin[group] + threadIdx.x; li < end[group];
       li += blockDim.x) {
    const uint *left = rows + size_t(li) * stride;
    uint remainder = uint(yof(left) % BC);
    if (indexed) {
      uint row = remainder / 127, column = remainder % 127;
      for (uint m = 0; m < 64; ++m) {
        uint target_row = row + m;
        if (target_row >= 119)
          target_row -= 119;
        uint term = 2 * m + parity;
        uint target = target_row * 127 + (term * term + column) % 127;
        for (uint j = heads[target & 511]; j != 0xffffffffu; j = next[j]) {
          if (remainders[j] != target)
            continue;
          uint ri = first + j;
          emit_match(left, rows + size_t(ri) * stride, li, ri, table, out,
                     out_stride, capacity, status, global_base, used, ties,
                     tie_capacity, compact);
        }
      }
    } else {
      for (uint ri = first; ri < first + count; ++ri) {
        const uint *right = rows + size_t(ri) * stride;
        uint rr = uint(yof(right) % BC);
        uint m = (rr / 127 + 119 - remainder / 127) % 119;
        if (m < 64 &&
            ((2 * m + parity) * (2 * m + parity) + remainder) % 127 == rr % 127)
          emit_match(left, right, li, ri, table, out, out_stride, capacity,
                     status, global_base, used, ties, tie_capacity, compact);
      }
    }
  }
}

// Compact GH3 rows store selected F1 hash prefixes. Reconstruct the exact leaf
// order on demand for the rare ties between equal maxima.
KernelParameters plot_config{};
__global__ void generate_selected(KernelParameters config, const uint *bitmap,
                                  uint *rows, uint capacity, uint *status) {
  uint block = blockIdx.x * blockDim.x + threadIdx.x;
  if (block >= (1u << 28))
    return;
  uint values[16];
  chacha(config, block, values);
  for (uint j = 0; j < 16; ++j) {
    uint bit = values[j] >> 13;
    if (!(bitmap[bit >> 5] & (1u << (bit & 31))))
      continue;
    uint slot = atomicAdd(status, 1);
    if (slot >= capacity) {
      atomicExch(status + 1, 1);
      continue;
    }
    uint x = block * 16 + j;
    uint *row = rows + size_t(slot) * 4;
    put64(row, U64(values[j]) << 6 | (x >> 26));
    row[2] = x;
    row[3] = x;
  }
}
__global__ void compactify_rows(KernelParameters config, uint table,
                                const uint *raw, uint raw_stride, uint *compact,
                                uint stride, uint n) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= n)
    return;
  const uint *r = raw + size_t(i) * raw_stride;
  uint *out = compact + size_t(i) * stride;
  if (table == 1 || table >= 6) {
    for (uint j = 0; j < raw_stride; ++j)
      out[j] = r[j];
    return;
  }
  uint meta = table == 2 ? 2 : table == 5 ? 3 : 4;
  uint copied = table <= 3 ? raw_stride : 2 + meta;
  for (uint j = 0; j < copied; ++j)
    out[j] = r[j];
  uint pairs = 1u << (table - 2);
  for (uint j = 0; j < pairs; ++j) {
    uint a = r[2 + meta + 2 * j], b = r[3 + meta + 2 * j];
    uint ha[16], hb[16];
    chacha(config, a >> 4, ha);
    chacha(config, b >> 4, hb);
    out[copied + j] = min(ha[a & 15], hb[b & 15]) >> 13;
  }
  if (table >= 4)
    out[copied + pairs] = r[raw_stride - 1];
}

std::vector<uint> sparse_next(std::vector<uint> host, uint table) {
  uint stride = STRIDE[table - 1], out_stride = STRIDE[table];
  uint n = uint(host.size() / stride);
  if (!n)
    return {};
  Gpu<uint> input(host.size());
  input.put(host.data(), host.size());
  auto order = sorted(input, stride, n);
  order->get(host.data(), host.size());
  std::vector<uint> ids, first, last;
  for (uint i = 0; i < n; ++i) {
    uint bucket = uint(yof(host.data() + size_t(i) * stride) / BC);
    if (ids.empty() || ids.back() != bucket) {
      if (!ids.empty())
        last.push_back(i);
      ids.push_back(bucket);
      first.push_back(i);
    }
  }
  last.push_back(n);
  Gpu<uint> gpu_ids(ids.size()), begin(first.size()), end(last.size());
  gpu_ids.put(ids.data(), ids.size());
  begin.put(first.data(), first.size());
  end.put(last.data(), last.size());
  uint capacity = n * 2 + 65536;
  Gpu<uint> output(size_t(capacity) * out_stride), status(3);
  status.zero();
  match_rows<<<ids.size(), 128>>>(
      order->p, stride, table, 0, uint(ids.size()), begin.p, end.p, output.p,
      out_stride, capacity, status.p, 0, nullptr, nullptr, 0, false, gpu_ids.p);
  synced();
  uint stats[3];
  status.get(stats, 3);
  if (stats[1])
    throw std::runtime_error("tie reconstruction overflow");
  std::vector<uint> result(size_t(stats[0]) * out_stride);
  output.get(result.data(), result.size());
  return result;
}
std::array<uint, 16> recover_fifth(const uint *target, bool archive = false) {
  std::vector<uint> bitmap(16384);
  for (uint i = 0; i < 8; ++i) {
    uint bit = target[(archive ? 2 : 5) + i];
    if (bit >= (1u << 19))
      throw std::runtime_error("invalid F5 prefix");
    bitmap[bit >> 5] |= 1u << (bit & 31);
    if (bit + 1 < (1u << 19))
      bitmap[(bit + 1) >> 5] |= 1u << ((bit + 1) & 31);
  }
  uint selected = 0;
  for (uint word : bitmap)
#ifdef _WIN32
    selected += __popcnt(word);
#else
    selected += __builtin_popcount(word);
#endif
  uint capacity = selected * 8192 * 2 + 65536;
  std::vector<uint> host;
  {
    Gpu<uint> bits(bitmap.size()), rows(size_t(capacity) * 4), status(2);
    bits.put(bitmap.data(), bitmap.size());
    status.zero();
    generate_selected<<<(1u << 28) / 256, 256>>>(plot_config, bits.p, rows.p,
                                                 capacity, status.p);
    synced();
    uint stats[2];
    status.get(stats, 2);
    if (stats[1])
      throw std::runtime_error("tie F1 reconstruction overflow");
    host.resize(size_t(stats[0]) * 4);
    rows.get(host.data(), host.size());
  }
  for (uint table = 2; table <= 5; ++table)
    host = sparse_next(std::move(host), table);
  std::vector<uint> compact_candidates;
  if (archive && !host.empty()) {
    Gpu<uint> raw(host.size()), compact(host.size() / 21 * 14);
    raw.put(host.data(), host.size());
    compactify_rows<<<(host.size() / 21 + 255) / 256, 256>>>(
        plot_config, 5, raw.p, 21, compact.p, 14, uint(host.size() / 21));
    compact_candidates.resize(host.size() / 21 * 14);
    compact.get(compact_candidates.data(), compact_candidates.size());
  }
  std::array<uint, 16> found{};
  bool matched = false;
  for (size_t i = 0; i < host.size(); i += 21) {
    if (!std::equal(target, target + (archive ? 2 : 5), host.data() + i))
      continue;
    if (archive) {
      std::array<uint, 8> expected, actual;
      std::copy(target + 2, target + 10, expected.begin());
      auto first = compact_candidates.data() + i / 21 * 14 + 5;
      std::copy(first, first + 8, actual.begin());
      std::sort(expected.begin(), expected.end());
      std::sort(actual.begin(), actual.end());
      if (expected != actual)
        continue;
    }
    std::array<uint, 16> xs;
    std::copy(host.data() + i + 5, host.data() + i + 21, xs.begin());
    if (matched && found != xs)
      throw std::runtime_error("ambiguous F5 tie reconstruction");
    found = xs;
    matched = true;
  }
  if (!matched)
    throw std::runtime_error("F5 tie did not reconstruct");
  return found;
}

__global__ void make_bitmaps(KernelParameters config, const uint *rows, uint n,
                             U64 global_base, const uint *used, uint partition,
                             uint *maps, bool compact = false) {
  uint i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i >= n ||
      !(used[(global_base + i) >> 5] & (1u << ((global_base + i) & 31))))
    return;
  const uint *row = rows + size_t(i) * (compact ? 10 : 21);
  uint bucket = uint(yof(row) >> c30::bucket_shift) - partition * c30::maps_per_partition;
  for (uint pair = 0; pair < 8; ++pair) {
    if (compact) {
      uint bit = row[2 + pair];
      atomicOr(maps + size_t(bucket) * 16384 + (bit >> 5), 1u << (bit & 31));
      continue;
    }
    uint a = row[5 + pair * 2], b = row[6 + pair * 2];
    uint ha[16], hb[16];
    chacha(config, a >> 4, ha);
    chacha(config, b >> 4, hb);
    uint bit = min(ha[a & 15], hb[b & 15]) >> 13;
    atomicOr(maps + size_t(bucket) * 16384 + (bit >> 5), 1u << (bit & 31));
  }
}

std::string part_path(const fs::path &root, uint table, uint p,
                      bool sorted5 = false) {
  char name[64];
  std::snprintf(name, sizeof(name),
                sorted5 ? "f5-sorted-%03u.bin" : "f%u-%03u.bin",
                sorted5 ? p : table, p);
  fs::path directory = root;
  if (!fast_scratch.empty()) {
    if (!sorted5 && table <= 3 && (!ram_store || secondary_scratch.empty()))
      directory = fast_scratch;
    else if (!secondary_scratch.empty()) {
      if constexpr (c30::level == 30) {
        directory = p % 2 ? secondary_scratch : fast_scratch;
      } else {
        bool primary = ram_store
            ? p * primary_partitions / PARTS != (p + 1) * primary_partitions / PARTS
            : p % 2 == 0;
        directory = primary ? fast_scratch : secondary_scratch;
      }
    }
  }
  return (directory / name).string();
}

fs::path auxiliary_path(const fs::path &root, const std::string &name,
                        uint partition) {
  if (secondary_scratch.empty())
    return root / name;
  fs::path target = (partition % 2 ? secondary_scratch : fast_scratch) / name;
  fs::path link = root / name;
  if (fs::symlink_status(link).type() == fs::file_type::not_found)
    fs::create_symlink(target, link);
  else if (!fs::is_symlink(link) || fs::read_symlink(link) != target)
    throw std::runtime_error(
        "scratch auxiliary path does not match configured NVMe directories");
  return link;
}
void write_all(FILE *file, const void *data, size_t bytes) {
  if (bytes && std::fwrite(data, 1, bytes, file) != bytes)
    throw std::runtime_error("scratch write failed");
}
std::vector<uint> read_rows(const fs::path &path, uint stride,
                            bool consume = false) {
  uint table, partition;
  if (ram_store && compact_path(path, table, partition)) {
    if (stride != c30::raw_words[table])
      throw std::runtime_error("compact table stride mismatch");
    size_t bytes = ram_store->size(path.string()),
           width = c30::packed_bytes[table];
    if (bytes % width)
      throw std::runtime_error("truncated compact table");
    std::vector<uint> rows(bytes / width * stride);
    constexpr size_t batch = 65536;
    std::vector<uint8_t> packed(batch * width);
    for (size_t start = 0; start < bytes / width; start += batch) {
      size_t n = std::min(batch, bytes / width - start);
      ram_store->read(path.string(), start * width, packed.data(), n * width);
      for (size_t i = 0; i < n; ++i)
        c30::unpack(table, partition, packed.data() + i * width,
                    rows.data() + (start + i) * stride);
    }
    if (consume)
      ram_store->erase(path.string());
    return rows;
  }
  size_t bytes = fs::file_size(path);
  if (bytes % (stride * 4))
    throw std::runtime_error("truncated scratch table");
  std::vector<uint> rows(bytes / 4);
  std::ifstream file(path, std::ios::binary);
  if (bytes && !file.read(reinterpret_cast<char *>(rows.data()), bytes))
    throw std::runtime_error("scratch read failed");
  return rows;
}
void append_compact(const fs::path &path, uint table, uint partition,
                    const uint *rows, size_t count) {
  constexpr size_t batch = 65536;
  size_t width = c30::packed_bytes[table];
  std::vector<uint8_t> packed(std::min(count, batch) * width);
  for (size_t start = 0; start < count; start += batch) {
    size_t n = std::min(batch, count - start);
    for (size_t i = 0; i < n; ++i)
      c30::pack(table, partition, rows + (start + i) * c30::raw_words[table],
                packed.data() + i * width);
    ram_store->append(path.string(), packed.data(), n * width);
  }
}
void write_rows(const fs::path &path, const std::vector<uint> &rows) {
  uint table, partition;
  if (ram_store && compact_path(path, table, partition)) {
    ram_store->create(path.string());
    append_compact(path, table, partition, rows.data(),
                   rows.size() / c30::raw_words[table]);
    return;
  }
  std::ofstream file(path, std::ios::binary | std::ios::trunc);
  if (!file.write(reinterpret_cast<const char *>(rows.data()), rows.size() * 4))
    throw std::runtime_error("scratch write failed");
}
std::unique_ptr<Gpu<uint>> decode_compact_gpu(c30::Store::Buffer host,
                                              uint table, uint partition,
                                              uint extra, uint &count) {
  uint width = c30::packed_bytes[table], stride = c30::raw_words[table];
  size_t bytes = host.size;
  if (bytes % width || bytes / width > 50000000)
    throw std::runtime_error("compact partition exceeds bounds");
  count = uint(bytes / width);
  auto result = std::make_unique<Gpu<uint>>(size_t(count + extra) * stride);
  if (count) {
    Gpu<unsigned char> packed(bytes);
    packed.put(host.data.get(), bytes);
    unpack_compact_rows<<<(count + 255) / 256, 256>>>(
        packed.p, width, table, partition, count, result->p, stride);
    synced();
  }
  return result;
}
void write_compact_gpu(const fs::path &path, uint table, const Gpu<uint> &rows,
                       uint count) {
  uint width = c30::packed_bytes[table], stride = c30::raw_words[table];
  ram_store->create(path.string());
  if (!count)
    return;
  Gpu<unsigned char> packed(size_t(count) * width);
  Gpu<uint> error(1);
  error.zero();
  pack_compact_rows<<<(count + 255) / 256, 256>>>(
      rows.p, stride, table, count, packed.p, width, nullptr, error.p);
  synced();
  uint failed;
  error.get(&failed, 1);
  if (failed)
    throw std::runtime_error("GPU archive packing failed");
  std::unique_ptr<unsigned char[]> host(new unsigned char[packed.size]);
  packed.get(host.get(), packed.size);
  ram_store->append(path.string(), host.get(), packed.size);
}

struct Outputs {
  std::array<FILE *, PARTS> files{};
  std::array<std::unique_ptr<char[]>, PARTS> buffers;
  uint table, stride;
  fs::path root;
  std::future<void> pending;
  Outputs(const fs::path &root, uint t)
      : table(t), stride(ram_store ? c30::raw_words[t] : STRIDE[t]),
        root(root) {
    if (ram_store) {
      for (uint p = 0; p < PARTS; ++p)
        ram_store->create(part_path(root, t, p));
      return;
    }
    for (uint p = 0; p < PARTS; ++p) {
      files[p] = std::fopen(part_path(root, t, p).c_str(), "wb");
      if (!files[p])
        throw std::runtime_error("cannot create scratch partition");
      // 8 GiB of host write buffers turn the disk-backed transpose into
      // large sequential writes instead of tens of thousands of seeks.
      buffers[p] = std::make_unique<char[]>(32 << 20);
      if (std::setvbuf(files[p], buffers[p].get(), _IOFBF, 32 << 20))
        throw std::runtime_error("scratch buffering failed");
    }
  }
  void close() {
    if (pending.valid())
      pending.get();
    for (auto &file : files)
      if (file) {
        int status = std::fclose(file);
        file = nullptr;
        if (status)
          throw std::runtime_error("closing scratch partition failed");
      }
  }
  ~Outputs() {
    if (pending.valid())
      pending.wait();
    for (auto file : files)
      if (file)
        std::fclose(file);
  }
  void append_gpu(const Gpu<uint> &rows, uint count) {
    if (!ram_store)
      throw std::runtime_error("GPU packing needs a RAM table store");
    if (pending.valid())
      pending.get();
    if (!count)
      return;
    uint width = c30::packed_bytes[table];
    Gpu<unsigned char> packed(size_t(count) * width);
    Gpu<uint> starts(PARTS), error(1);
    ck(cudaMemset(starts.p, 255, PARTS * 4));
    error.zero();
    pack_compact_rows<<<(count + 255) / 256, 256>>>(
        rows.p, stride, table, count, packed.p, width, starts.p, error.p);
    synced();
    uint failed;
    error.get(&failed, 1);
    if (failed)
      throw std::runtime_error("GPU compact packing overflow " +
                               std::to_string(failed));
    std::array<uint, PARTS + 1> offsets;
    starts.get(offsets.data(), PARTS);
    offsets[PARTS] = count;
    for (int p = PARTS - 1; p >= 0; --p)
      if (offsets[p] == 0xffffffffu)
        offsets[p] = offsets[p + 1];
    std::vector<unsigned char> host(size_t(count) * width);
    packed.get(host.data(), host.size());
    pending = std::async(
        std::launch::async, [this, offsets, width, host = std::move(host)] {
          for (uint p = 0; p < PARTS; ++p) {
            if (offsets[p] > offsets[p + 1])
              throw std::runtime_error("unsorted GPU compact partitions");
            if (offsets[p] != offsets[p + 1])
              ram_store->append(part_path(root, table, p),
                                host.data() + size_t(offsets[p]) * width,
                                size_t(offsets[p + 1] - offsets[p]) * width);
          }
        });
  }
  void append(const std::vector<uint> &rows) {
    size_t n = rows.size() / stride, start = 0;
    while (start < n) {
      auto key = [&](size_t i) {
        return table == 7 ? U64(rows[i * stride]) << 6
                          : yof(rows.data() + i * stride);
      };
      uint p = uint(key(start) >> SHIFT);
      size_t lo = start + 1, hi = n;
      while (lo < hi) {
        size_t mid = (lo + hi) / 2;
        if ((key(mid) >> SHIFT) == p)
          lo = mid + 1;
        else
          hi = mid;
      }
      if (ram_store)
        append_compact(part_path(root, table, p), table, p,
                       rows.data() + start * stride, lo - start);
      else
        write_all(files[p], rows.data() + start * stride,
                  (lo - start) * stride * 4);
      start = lo;
    }
  }
};
KernelParameters config_for(const std::string &id) {
  if (id.size() != 64 ||
      id.find_first_not_of("0123456789abcdefABCDEF") != std::string::npos)
    throw std::runtime_error("invalid plot ID");
  unsigned char key[32] = {1};
  for (uint i = 0; i < 31; ++i)
    key[i + 1] = std::stoul(id.substr(i * 2, 2), nullptr, 16);
  KernelParameters config{};
  for (uint i = 0; i < 8; ++i)
    std::memcpy(config.words + 8 + i, key + 4 * i, 4);
  // Precompute all first-column ChaCha quarter rounds independent of the
  // counter.
  auto rot = [](uint x, uint n) { return (x << n) | (x >> (32 - n)); };
  for (uint column = 1; column < 4; ++column) {
    uint a = column == 1 ? 0x3320646e : column == 2 ? 0x79622d32 : 0x6b206574;
    uint b = config.words[8 + column], c = config.words[12 + column], d = 0;
    a += b;
    d = rot(d ^ a, 16);
    c += d;
    b = rot(b ^ c, 12);
    a += b;
    d = rot(d ^ a, 8);
    c += d;
    b = rot(b ^ c, 7);
    config.words[16 + column - 1] = a;
    config.words[19 + column - 1] = b;
    config.words[22 + column - 1] = c;
    config.words[25 + column - 1] = d;
  }
  return config;
}
void progress(const std::string &message) {
  static auto start = std::chrono::steady_clock::now();
  auto seconds = std::chrono::duration_cast<std::chrono::seconds>(
                     std::chrono::steady_clock::now() - start)
                     .count();
  std::fprintf(stderr, "[%llds] %s\n", (long long)seconds, message.c_str());
  std::fflush(stderr);
}
void marker(const fs::path &root, uint phase) {
  if (ram_store) {
    ram_store->trim();
#ifdef _WIN32
    PROCESS_MEMORY_COUNTERS usage{};
    if (!GetProcessMemoryInfo(GetCurrentProcess(), &usage, sizeof usage))
      throw std::runtime_error("cannot read peak RAM usage");
    progress("Host peak RSS=" + std::to_string(usage.PeakWorkingSetSize >> 20) +
             " MiB");
#else
    struct rusage usage{};
    if (getrusage(RUSAGE_SELF, &usage))
      throw std::runtime_error("cannot read peak RAM usage");
    progress("Host peak RSS=" + std::to_string(usage.ru_maxrss / 1024) +
             " MiB");
#endif
    progress(
        "RAM phase " + std::to_string(phase) +
        ": resident=" + std::to_string(ram_store->resident() >> 20) +
        " MiB, peak=" + std::to_string(ram_store->peak() >> 20) +
        " MiB, spill writes=" + std::to_string(ram_store->written() >> 20) +
        " MiB, spill reads=" + std::to_string(ram_store->read_bytes() >> 20) +
        " MiB");
    return;
  }
  std::ofstream file(root / ("phase-" + std::to_string(phase) + ".done"));
  file << "complete\n";
  if (!file)
    throw std::runtime_error("checkpoint write failed");
}
bool done(const fs::path &root, uint phase) {
  return fs::exists(root / ("phase-" + std::to_string(phase) + ".done"));
}
void remove_table(const fs::path &root, uint table) {
  for (uint p = 0; p < PARTS; ++p) {
    if (ram_store)
      ram_store->erase(part_path(root, table, p));
    else
      fs::remove(part_path(root, table, p));
  }
}
void phase_one(const fs::path &root, KernelParameters config) {
  Outputs output(root, 1);
  constexpr uint batch = 1 << 24;
  for (U64 start = 0; start < (1ull << 32); start += batch) {
    Gpu<uint> rows(size_t(batch) * 4);
    generate<<<(batch / 16 + 255) / 256, 256>>>(config, uint(start / 16),
                                                batch / 16, rows.p);
    auto order = sorted(rows, 4, batch, false, bool(ram_store));
    if (ram_store)
      output.append_gpu(*order, batch);
    else {
      std::vector<uint> host(size_t(batch) * 4);
      order->get(host.data(), host.size());
      output.append(host);
    }
    if ((start / batch) % 8 == 0)
      progress("F1 " + std::to_string(start + batch) + " / 4294967296");
  }
  output.close();
  marker(root, 1);
}
std::vector<U64> fifth_prefix(const fs::path &root) {
  std::vector<U64> prefix(257);
  for (uint p = 0; p < PARTS; ++p)
    prefix[p + 1] =
        prefix[p] +
        (ram_store ? ram_store->size(part_path(root, 5, p, true)) /
                         c30::packed_bytes[8]
                   : fs::file_size(part_path(root, 5, p, true)) / (21 * 4));
  return prefix;
}
std::array<uint, 16> fifth_xs(const fs::path &root,
                              const std::vector<U64> &prefix, U64 index) {
  uint p = uint(std::upper_bound(prefix.begin(), prefix.end(), index) -
                prefix.begin() - 1);
  if (p >= 256)
    throw std::runtime_error("F5 reference outside table");
  if (ram_store) {
    static std::map<U64, std::array<uint, 16>> cache;
    auto known = cache.find(index);
    if (known != cache.end())
      return known->second;
    std::array<uint8_t, c30::packed_bytes[8]> packed{};
    uint row[c30::raw_words[8]];
    ram_store->read(part_path(root, 5, p, true),
                    (index - prefix[p]) * packed.size(), packed.data(),
                    packed.size());
    c30::unpack(8, p, packed.data(), row);
    auto xs = recover_fifth(row, true);
    cache.emplace(index, xs);
    return xs;
  }
  std::ifstream file(part_path(root, 5, p, true), std::ios::binary);
  file.seekg((index - prefix[p]) * 84 + 20);
  std::array<uint, 16> xs{};
  if (!file.read(reinterpret_cast<char *>(xs.data()), 64))
    throw std::runtime_error("F5 tie read failed");
  return xs;
}
void forward(const fs::path &root, uint table) {
  using Clock = std::chrono::steady_clock;
  std::array<double, 6> seconds{};
  U64 tie_count = 0;
  auto tick = Clock::now();
  auto lap = [&](size_t stage) {
    auto now = Clock::now();
    seconds[stage] += std::chrono::duration<double>(now - tick).count();
    tick = now;
  };
  uint stride = ram_store ? c30::raw_words[table - 1] : STRIDE[table - 1];
  uint out_stride = ram_store ? c30::raw_words[table] : STRIDE[table];
  Outputs output(root, table);
  std::vector<uint> carry;
  U64 count = 0, total_out = 0;
  std::vector<U64> prefix;
  std::unique_ptr<Gpu<uint>> used;
  std::ofstream witnesses;
  if (table == 7 && !ram_store)
    witnesses.open(root / "witnesses.bin", std::ios::binary | std::ios::trunc);
  if (table == 7) {
    prefix = fifth_prefix(root);
    used = std::make_unique<Gpu<uint>>((prefix.back() + 31) / 32);
    used->zero();
  }
  std::future<c30::Store::Buffer> next;
  if (ram_store)
    next = ram_store->prefetch(part_path(root, table - 1, 0));
  for (uint p = 0; p < PARTS; ++p) {
    tick = Clock::now();
    auto source = part_path(root, table - 1, p);
    if (!ram_store && table == 6 && fs::exists(part_path(root, 5, p, true)))
      source = part_path(root, 5, p, true);
    std::vector<uint> host;
    uint own, old_carry = uint(carry.size() / stride);
    std::unique_ptr<Gpu<uint>> input;
    if (ram_store) {
      auto packed = next.get();
      if (p + 1 < PARTS)
        next = ram_store->prefetch(part_path(root, table - 1, p + 1));
      input =
          decode_compact_gpu(std::move(packed), table - 1, p, old_carry, own);
      if (old_carry)
        ck(cudaMemcpy(input->p + size_t(own) * stride, carry.data(),
                      carry.size() * 4, cudaMemcpyHostToDevice));
    } else {
      host = read_rows(source, stride);
      if (host.size() / stride > 50000000)
        throw std::runtime_error("partition exceeds bounded plotting capacity");
      own = uint(host.size() / stride);
      host.insert(host.end(), carry.begin(), carry.end());
      input = std::make_unique<Gpu<uint>>(host.size());
      input->put(host.data(), host.size());
    }
    uint n = own + old_carry;
    if (!n)
      continue;
    lap(0);
    auto order = sorted(*input, stride, n);
    if (!ram_store)
      order->get(host.data(), host.size());
    lap(1);
    if (table == 6) {
      auto destination = part_path(root, 5, p, true);
      if (ram_store) {
        Gpu<uint> archive(size_t(own) * 10);
        archive_fifth<<<(own + 255) / 256, 256>>>(order->p, stride, old_carry,
                                                  own, archive.p);
        write_compact_gpu(destination, 8, archive, own);
      } else {
        std::vector<uint> own_rows(host.begin() + size_t(old_carry) * stride,
                                   host.end());
        auto temporary = destination + ".tmp";
        write_rows(temporary, own_rows);
        fs::rename(temporary, destination);
        fs::remove(part_path(root, 5, p));
      }
    }
    lap(2);
    uint base, last;
    if (ram_store) {
      uint edge[2];
      ck(cudaMemcpy(edge, order->p, sizeof(edge), cudaMemcpyDeviceToHost));
      base = uint(yof(edge) / BC);
      ck(cudaMemcpy(edge, order->p + size_t(n - 1) * stride, sizeof(edge),
                    cudaMemcpyDeviceToHost));
      last = uint(yof(edge) / BC);
      Gpu<uint> tail(1);
      tail.put(&n, 1);
      find_tail<<<(n + 255) / 256, 256>>>(order->p, stride, n, last, tail.p);
      uint start;
      tail.get(&start, 1);
      carry.resize(size_t(n - start) * stride);
      ck(cudaMemcpy(carry.data(), order->p + size_t(start) * stride,
                    carry.size() * 4, cudaMemcpyDeviceToHost));
    } else {
      base = uint(yof(host.data()) / BC);
      last = uint(yof(host.data() + size_t(n - 1) * stride) / BC);
      size_t tail = n - 1;
      while (tail && yof(host.data() + (tail - 1) * stride) / BC == last)
        --tail;
      carry.assign(host.begin() + tail * stride, host.end());
    }
    uint groups = last - base + 1;
    if (groups > 100000)
      throw std::runtime_error("invalid partition bucket range");
    Gpu<uint> begin(groups), end(groups);
    ck(cudaMemset(begin.p, 255, groups * 4));
    end.zero();
    boundaries<<<(n + 255) / 256, 256>>>(order->p, stride, n, base, begin.p,
                                         end.p);
    uint capacity = n * 2 + 65536;
    Gpu<uint> result(size_t(capacity) * out_stride), status(3);
    status.zero();
    constexpr uint tie_cap = 65536;
    Gpu<Tie> ties(table == 7 || (ram_store && table == 6) ? tie_cap + 2 : 0);
    match_rows<<<groups, 128>>>(order->p, stride, table, base, groups, begin.p,
                                end.p, result.p, out_stride, capacity, status.p,
                                count - old_carry, used ? used->p : nullptr,
                                ties.p, tie_cap, bool(ram_store));
    synced();
    uint stats[3];
    status.get(stats, 3);
    lap(3);
    tie_count += stats[2];
    if (stats[1])
      throw std::runtime_error(
          "CUDA matching capacity exceeded; no plot published");
    if (table == 7 && !ram_store) {
      Tie samples[2];
      ck(cudaMemcpy(samples, ties.p + tie_cap, sizeof(samples),
                    cudaMemcpyDeviceToHost));
      for (uint sample = 0; sample < std::min(stats[0], 2u); ++sample) {
        unsigned char proof[288] = {};
        auto be = [](unsigned char *dst, uint value) {
          for (uint j = 0; j < 4; ++j)
            dst[j] = static_cast<unsigned char>(value >> ((3 - j) * 8));
        };
        be(proof, samples[sample].index);
        for (uint part = 0; part < 4; ++part) {
          auto xs = fifth_xs(root, prefix, samples[sample].ids[part]);
          for (uint j = 0; j < 16; ++j)
            be(proof + 32 + (part * 16 + j) * 4, xs[j]);
        }
        if (!witnesses.write(reinterpret_cast<const char *>(proof),
                             sizeof(proof)))
          throw std::runtime_error("proof witness write failed");
      }
      witnesses.flush();
    }
    if (stats[2]) {
      if (table == 6) {
        prefix.assign(PARTS + 1, 0);
        for (uint part = 0; part <= p; ++part)
          prefix[part + 1] =
              prefix[part] + ram_store->size(part_path(root, 5, part, true)) /
                                 c30::packed_bytes[8];
        for (uint part = p + 1; part < PARTS; ++part)
          prefix[part + 1] = prefix[part];
      }
      std::vector<Tie> records(stats[2]);
      ties.get(records.data(), records.size());
      for (auto &tie : records) {
        if (table == 6) {
          auto a = fifth_xs(root, prefix, tie.ids[0]);
          auto b = fifth_xs(root, prefix, tie.ids[1]);
          bool swap = std::lexicographical_compare(b.rbegin(), b.rend(),
                                                   a.rbegin(), a.rend());
          U64 ids[2] = {tie.ids[swap ? 1 : 0], tie.ids[swap ? 0 : 1]};
          ck(cudaMemcpy(result.p + size_t(tie.index) * out_stride + 4, ids,
                        sizeof(ids), cudaMemcpyHostToDevice));
          continue;
        }
        auto a0 = fifth_xs(root, prefix, tie.ids[0]),
             a1 = fifth_xs(root, prefix, tie.ids[1]);
        auto b0 = fifth_xs(root, prefix, tie.ids[2]),
             b1 = fifth_xs(root, prefix, tie.ids[3]);
        int cmp = 0;
        for (int i = 31; i >= 0; --i) {
          uint a = i >= 16 ? a1[i - 16] : a0[i],
               b = i >= 16 ? b1[i - 16] : b0[i];
          if (a != b) {
            cmp = a > b ? 1 : -1;
            break;
          }
        }
        bool swap = cmp > 0;
        uint high_side = tie.pad ? uint(swap) : uint(!swap);
        U64 encoded;
        ck(cudaMemcpy(&encoded, result.p + size_t(tie.index) * 4 + 2, 8,
                      cudaMemcpyDeviceToHost));
        encoded = (encoded & ~1ull) | (1 - high_side);
        ck(cudaMemcpy(result.p + size_t(tie.index) * 4 + 2, &encoded, 8,
                      cudaMemcpyHostToDevice));
      }
    }
    lap(4);
    auto out_order =
        sorted(result, out_stride, stats[0], table == 7, bool(ram_store));
    if (ram_store)
      output.append_gpu(*out_order, stats[0]);
    else {
      std::vector<uint> out_host(size_t(stats[0]) * out_stride);
      out_order->get(out_host.data(), out_host.size());
      output.append(out_host);
    }
    lap(5);
    count += own;
    total_out += stats[0];
    progress("F" + std::to_string(table) + " partition " +
             std::to_string(p + 1) +
             "/256, output=" + std::to_string(total_out));
  }
  tick = Clock::now();
  output.close();
  lap(5);
  progress("F" + std::to_string(table) +
           " wall-time breakdown: load=" + std::to_string(seconds[0]) +
           "s, sort=" + std::to_string(seconds[1]) +
           "s, archive=" + std::to_string(seconds[2]) +
           "s, match=" + std::to_string(seconds[3]) + "s, ties=" +
           std::to_string(seconds[4]) + "s (" + std::to_string(tie_count) +
           "), output=" + std::to_string(seconds[5]) + "s");
  if (used) {
    std::vector<uint> host(used->size);
    used->get(host.data(), host.size());
    write_rows(root / "f5-used.bin", host);
  }
  marker(root, table);
  remove_table(root, table - 1);
}
void final_sort(const fs::path &root) {
  std::unique_ptr<FILE, int (*)(FILE *)> output(nullptr, std::fclose);
  FILE *sink = stdout;
  if (!stream_bitmaps) {
    auto path = auxiliary_path(root, "f7.bin", 0);
    output.reset(std::fopen(path.string().c_str(), "wb"));
    if (!output)
      throw std::runtime_error("cannot create F7 output");
    sink = output.get();
  }
  std::future<c30::Store::Buffer> next;
  if (ram_store)
    next = ram_store->prefetch(part_path(root, 7, 0));
  for (uint p = 0; p < PARTS; ++p) {
    uint n;
    std::vector<uint> host;
    std::unique_ptr<Gpu<uint>> input;
    if (ram_store) {
      auto packed = next.get();
      if (p + 1 < PARTS)
        next = ram_store->prefetch(part_path(root, 7, p + 1));
      input = decode_compact_gpu(std::move(packed), 7, p, 0, n);
    } else {
      host = read_rows(part_path(root, 7, p), 4);
      n = uint(host.size() / 4);
      input = std::make_unique<Gpu<uint>>(host.size());
      input->put(host.data(), host.size());
    }
    auto order = sorted(*input, 4, n, true);
    host.resize(size_t(n) * 4);
    order->get(host.data(), host.size());
    write_all(sink, host.data(), host.size() * 4);
  }
  if (std::fflush(sink))
    throw std::runtime_error("F7 flush failed");
  if (output && std::fclose(output.release()))
    throw std::runtime_error("F7 close failed");
  marker(root, 8);
  remove_table(root, 7);
}
void bitmaps(const fs::path &root, KernelParameters config) {
  auto prefix = fifth_prefix(root);
  auto bits = read_rows(root / "f5-used.bin", 1);
  if (bits.size() != (prefix.back() + 31) / 32)
    throw std::runtime_error("invalid F5 used bitmap");
  Gpu<uint> used(bits.size());
  used.put(bits.data(), bits.size());
  constexpr size_t map_words = size_t(c30::maps_per_partition) * 16384;
  Gpu<uint> maps(map_words);
  std::vector<uint> host_maps(map_words);
  if (stream_bitmaps) {
    const char magic[8] = {'C', char('0' + c30::level / 10), char('0' + c30::level % 10), 'M', 'A', 'P', '0', '2'};
    write_all(stdout, magic, 8);
    unsigned char count[8];
    c30::put(count, stream_f7_count, 8);
    write_all(stdout, count, sizeof(count));
    if (std::fflush(stdout))
      throw std::runtime_error("bitmap stream header failed");
  }
  std::future<c30::Store::Buffer> next;
  if (ram_store)
    next = ram_store->prefetch(part_path(root, 5, 0, true));
  for (uint p = 0; p < PARTS; ++p) {
    auto path = auxiliary_path(root, "bitmap-" + std::to_string(p) + ".bin", p);
    if (!stream_bitmaps && fs::exists(path) &&
        fs::file_size(path) == map_words * 4)
      continue;
    uint count;
    std::unique_ptr<Gpu<uint>> rows;
    if (ram_store) {
      auto packed = next.get();
      if (p + 1 < PARTS)
        next = ram_store->prefetch(part_path(root, 5, p + 1, true));
      rows = decode_compact_gpu(std::move(packed), 8, p, 0, count);
    } else {
      auto host = read_rows(part_path(root, 5, p, true), 21);
      count = uint(host.size() / 21);
      rows = std::make_unique<Gpu<uint>>(host.size());
      rows->put(host.data(), host.size());
    }
    maps.zero();
    make_bitmaps<<<(count + 255) / 256, 256>>>(
        config, rows->p, count, prefix[p], used.p, p, maps.p, bool(ram_store));
    synced();
    maps.get(host_maps.data(), map_words);
    if (stream_bitmaps)
      write_all(stdout, host_maps.data(), host_maps.size() * 4);
    else
      write_rows(path, host_maps);
    progress("C" + std::to_string(c30::level) + " bitmaps " + std::to_string(p + 1) + "/256");
  }
  if (stream_bitmaps && std::fflush(stdout))
    throw std::runtime_error("bitmap stream flush failed");
  marker(root, 9);
}
// Small, deterministic GPU vectors let the Rust tests compare both hash
// functions against independently implemented CPU code before a full-sized run.
void vectors(const fs::path &root, KernelParameters config) {
  Gpu<uint> rows(4096 * 4);
  generate<<<16, 256>>>(config, 0, 256, rows.p);
  synced();
  std::vector<uint> host(4096 * 4);
  rows.get(host.data(), host.size());
  write_rows(root / "f1-vectors.bin", host);
  Gpu<uint> hashes(6 * 128 * 6);
  fx_vectors<<<3, 256>>>(hashes.p);
  synced();
  host.resize(6 * 128 * 6);
  hashes.get(host.data(), host.size());
  write_rows(root / "fx-vectors.bin", host);
  for (uint table = 2; table <= 7; ++table) {
    uint stride = STRIDE[table - 1], out_stride = STRIDE[table];
    std::vector<uint> input(5 * stride);
    for (uint i = 0; i < 5; ++i) {
      uint *row = input.data() + i * stride;
      U64 value = i < 2 ? 17 : i < 4 ? BC + 17 : BC + 8019;
      row[0] = uint(value);
      row[1] = uint(value >> 32);
      for (uint j = 2; j < stride; ++j)
        row[j] = i * 100 + j;
      if (table == 7) {
        row[4] = 10 + i * 2;
        row[5] = 0;
        row[6] = 11 + i * 2;
        row[7] = 0;
        row[8] = i + 1;
        row[9] = 100 + i;
        row[10] = i & 1;
        row[11] = 0;
      }
    }
    Gpu<uint> gpu_input(input.size());
    gpu_input.put(input.data(), input.size());
    Gpu<uint> begin(2), end(2);
    uint begin_host[2] = {0, 2}, end_host[2] = {2, 5};
    begin.put(begin_host, 2);
    end.put(end_host, 2);
    Gpu<uint> result(16 * out_stride), status(3), used(32);
    status.zero();
    used.zero();
    Gpu<Tie> ties(18);
    match_rows<<<2, 128>>>(gpu_input.p, stride, table, 0, 2, begin.p, end.p,
                           result.p, out_stride, 16, status.p, 100, used.p,
                           ties.p, 16);
    synced();
    uint stats[3];
    status.get(stats, 3);
    if (stats[0] != 6 || stats[1] != 0 || stats[2] != 0)
      throw std::runtime_error("synthetic CUDA matching test failed");
    std::vector<uint> output(stats[0] * out_stride);
    result.get(output.data(), output.size());
    write_rows(root / ("match-input-" + std::to_string(table) + ".bin"), input);
    write_rows(root / ("match-output-" + std::to_string(table) + ".bin"),
               output);
  }
}
__global__ void compare_words(const uint *a, const uint *b, size_t n,
                              uint *different) {
  size_t i = size_t(blockIdx.x) * blockDim.x + threadIdx.x;
  if (i < n && a[i] != b[i])
    atomicExch(different, 1);
}

void indexed_matching_checks() {
  for (uint per_bucket : {64u, 256u, 1025u}) {
    uint groups = per_bucket == 256 ? 4096 : 32;
    uint n = groups * per_bucket;
    std::vector<uint> input(size_t(n) * 6), begin(groups), end(groups);
    uint rng = 0x5d31a792;
    auto random = [&]() {
      rng ^= rng << 13;
      rng ^= rng >> 17;
      rng ^= rng << 5;
      return rng;
    };
    for (uint b = 0; b < groups; ++b) {
      begin[b] = b * per_bucket;
      end[b] = (b + 1) * per_bucket;
      for (uint j = 0; j < per_bucket; ++j) {
        uint *r = input.data() + size_t(b * per_bucket + j) * 6;
        U64 y = U64(b) * BC + (j % 32 == 0 ? 17 : random() % BC);
        r[0] = uint(y);
        r[1] = uint(y >> 32);
        r[2] = random();
        r[3] = random();
        r[4] = std::min(r[2], r[3]);
        r[5] = std::max(r[2], r[3]);
      }
    }
    Gpu<uint> rows(input.size()), first(groups), last(groups);
    rows.put(input.data(), input.size());
    first.put(begin.data(), groups);
    last.put(end.data(), groups);
    std::vector<std::array<uint, 10>> reference;
    float timings[2];
    for (uint version = 0; version < 2; ++version) {
      uint capacity = n * 8;
      Gpu<uint> output(size_t(capacity) * 10), status(3);
      status.zero();
      cudaEvent_t start, stop;
      ck(cudaEventCreate(&start));
      ck(cudaEventCreate(&stop));
      ck(cudaEventRecord(start));
      match_rows<<<groups, 128>>>(rows.p, 6, 3, 0, groups, first.p, last.p,
                                  output.p, 10, capacity, status.p, 0, nullptr,
                                  nullptr, 0, false, nullptr, version != 0);
      ck(cudaEventRecord(stop));
      ck(cudaEventSynchronize(stop));
      ck(cudaEventElapsedTime(&timings[version], start, stop));
      ck(cudaEventDestroy(start));
      ck(cudaEventDestroy(stop));
      uint stats[3];
      status.get(stats, 3);
      if (stats[1] || !stats[0])
        throw std::runtime_error("indexed matching test capacity failure");
      std::vector<std::array<uint, 10>> result(stats[0]);
      output.get(reinterpret_cast<uint *>(result.data()),
                 size_t(stats[0]) * 10);
      std::sort(result.begin(), result.end());
      if (!version)
        reference = std::move(result);
      else if (result != reference)
        throw std::runtime_error("indexed matcher lost or duplicated matches");
    }
    progress("Matching " + std::to_string(per_bucket) +
             " rows/bucket: scan=" + std::to_string(timings[0]) +
             " ms, indexed=" + std::to_string(timings[1]) + " ms; identical " +
             std::to_string(reference.size()) + " rows");
  }
}

void partition_sort_checks() {
  constexpr uint count = 65536;
  uint rng = 0x9e37f31a;
  std::vector<std::array<uint, 4>> rows(count), output(count);
  for (auto &r : rows) {
    rng ^= rng << 13;
    rng ^= rng >> 17;
    rng ^= rng << 5;
    r = {rng, rng & 63, rng ^ 0x1337, ~rng};
  }
  Gpu<uint> input(size_t(count) * 4);
  input.put(reinterpret_cast<const uint *>(rows.data()), input.size);
  for (bool final : {false, true}) {
    auto order = sorted(input, 4, count, final, true);
    order->get(reinterpret_cast<uint *>(output.data()), order->size);
    uint previous = 0;
    for (const auto &r : output) {
      uint partition = final ? r[0] >> 24 : uint(yof(r.data()) >> SHIFT);
      if (partition < previous)
        throw std::runtime_error("partition-only radix order is incorrect");
      previous = partition;
    }
    auto expected = rows;
    std::sort(expected.begin(), expected.end());
    std::sort(output.begin(), output.end());
    if (output != expected)
      throw std::runtime_error("partition-only radix sort lost records");
  }
}

void gpu_codec_checks() {
  partition_sort_checks();
  uint state = 0x319ab782u;
  auto random = [&]() {
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state;
  };
  constexpr uint count = 4096;
  for (uint table = 1; table <= 8; ++table) {
    uint stride = c30::raw_words[table], width = c30::packed_bytes[table];
    std::vector<uint> rows(size_t(count) * stride);
    std::vector<unsigned char> expected(size_t(count) * width),
        actual(expected.size());
    for (uint i = 0; i < count; ++i) {
      uint *row = rows.data() + size_t(i) * stride;
      for (uint j = 0; j < stride; ++j)
        row[j] = random();
      U64 y = (U64(i / 16) << 30) | (random() & ((1u << 30) - 1));
      row[0] = uint(y);
      row[1] = uint(y >> 32);
      if ((table >= 2 && table <= 5) || table == 8) {
        uint meta = table == 8 ? 0 : table == 2 ? 2 : table == 5 ? 3 : 4;
        uint offset = table <= 3 ? 2 + meta + (1u << (table - 1)) : 2 + meta;
        uint n = table == 8 ? 8 : 1u << (table - 2);
        for (uint j = 0; j < n; ++j)
          row[offset + j] &= (1u << 19) - 1;
      }
      if (table == 6) {
        row[5] &= 1;
        row[7] &= 1;
        row[8] &= (1u << c30::bucket_bits) - 1;
        row[10] &= 1;
        row[11] = 0;
      }
      if (table == 7) {
        row[0] = (i / 16 << 24) | (random() & 0xffffff);
        row[1] &= 3;
        row[3] &= (1u << (c30::pointer_bits - 32)) - 1;
      }
      c30::pack(table, i / 16, row, expected.data() + size_t(i) * width);
    }
    Gpu<uint> input(rows.size()), starts(PARTS), error(1);
    Gpu<unsigned char> output(actual.size());
    input.put(rows.data(), rows.size());
    error.zero();
    ck(cudaMemset(starts.p, 255, PARTS * 4));
    pack_compact_rows<<<count / 256, 256>>>(input.p, stride, table, count,
                                            output.p, width, starts.p, error.p);
    synced();
    uint failed;
    error.get(&failed, 1);
    output.get(actual.data(), actual.size());
    if (failed || expected != actual)
      throw std::runtime_error("GPU compact codec mismatch at table " +
                               std::to_string(table));
    Gpu<uint> decoded(rows.size());
    for (uint p = 0; p < PARTS; ++p)
      unpack_compact_rows<<<1, 32>>>(
          output.p + size_t(p) * 16 * width, width, table, p, 16,
          decoded.p + size_t(p) * 16 * stride, stride);
    synced();
    std::vector<uint> decoded_host(rows.size());
    decoded.get(decoded_host.data(), decoded_host.size());
    for (uint i = 0; i < count; ++i)
      c30::unpack(table, i / 16, expected.data() + size_t(i) * width,
                  rows.data() + size_t(i) * stride);
    if (decoded_host != rows)
      throw std::runtime_error("GPU compact decoder mismatch at table " +
                               std::to_string(table));
    uint offsets[PARTS];
    starts.get(offsets, PARTS);
    for (uint p = 0; p < PARTS; ++p)
      if (offsets[p] != p * 16)
        throw std::runtime_error("GPU partition offsets mismatch");
  }
}

void compact_checks(const fs::path &root, KernelParameters config) {
  gpu_codec_checks();
  indexed_matching_checks();
  for (uint table = 2; table <= 7; ++table) {
    uint stride = STRIDE[table - 1], out_stride = STRIDE[table];
    auto input = read_rows(
        root / ("match-input-" + std::to_string(table) + ".bin"), stride);
    // Synthetic vectors have genuine matching y's. Canonicalize their proof
    // leaves so maxima are a valid first-order comparison key.
    if (table <= 6) {
      uint previous = table - 1;
      uint meta = previous == 1 ? 1 : previous == 2 ? 2 : previous == 5 ? 3 : 4;
      uint count = 1u << (previous - 1);
      for (uint i = 0; i < 5; ++i) {
        uint *xs = input.data() + size_t(i) * stride + 2 + meta;
        std::sort(xs, xs + count);
      }
    }
    Gpu<uint> raw(input.size());
    raw.put(input.data(), input.size());
    uint compact_stride = c30::raw_words[table - 1],
         compact_out = c30::raw_words[table];
    Gpu<uint> compact(5 * compact_stride);
    compactify_rows<<<1, 256>>>(config, table - 1, raw.p, stride, compact.p,
                                compact_stride, 5);
    Gpu<uint> begin(2), end(2);
    uint bh[2] = {0, 2}, eh[2] = {2, 5};
    begin.put(bh, 2);
    end.put(eh, 2);
    std::vector<std::vector<uint>> actual[2];
    for (uint version = 0; version < 2; ++version) {
      uint width = version ? compact_out : out_stride;
      Gpu<uint> result(16 * width), status(3), used(32);
      Gpu<Tie> ties(18);
      status.zero();
      used.zero();
      match_rows<<<2, 128>>>(
          version ? compact.p : raw.p, version ? compact_stride : stride, table,
          0, 2, begin.p, end.p, result.p, width, 16, status.p, 100, used.p,
          ties.p, 16, version != 0, nullptr, version != 0);
      synced();
      uint stats[3];
      status.get(stats, 3);
      if (stats[0] != 6 || stats[1] || stats[2])
        throw std::runtime_error("compact matching vector failed");
      Gpu<uint> normalized(6 * compact_out);
      if (!version)
        compactify_rows<<<1, 256>>>(config, table, result.p, out_stride,
                                    normalized.p, compact_out, 6);
      std::vector<uint> host(6 * compact_out);
      (version ? result : normalized).get(host.data(), host.size());
      for (uint i = 0; i < 6; ++i) {
        std::vector<uint> row(host.begin() + i * compact_out,
                              host.begin() + (i + 1) * compact_out);
        if (table == 2)
          row[6] = 0; // synthetic F1 y=17, not a ChaCha output
        if (table >= 3 && table <= 5) {
          uint meta = table == 5 ? 3 : 4;
          uint offset = table == 3 ? 10 : 2 + meta;
          std::sort(row.begin() + offset,
                    row.begin() + offset + (1u << (table - 2)));
        }
        actual[version].push_back(std::move(row));
      }
      std::sort(actual[version].begin(), actual[version].end());
    }
    if (actual[0] != actual[1])
      throw std::runtime_error("compact/legacy matching mismatch at F" +
                               std::to_string(table));
  }
  auto samples = read_rows(root / "f5-sample.bin", 21);
  uint n = uint(samples.size() / 21);
  Gpu<uint> raw(samples.size()), compact(size_t(n) * 14);
  raw.put(samples.data(), samples.size());
  compactify_rows<<<(n + 255) / 256, 256>>>(config, 5, raw.p, 21, compact.p, 14,
                                            n);
  std::vector<uint> host(size_t(n) * 14);
  compact.get(host.data(), host.size());
  for (uint i = 0; i < n; ++i) {
    auto recovered = recover_fifth(host.data() + size_t(i) * 14);
    if (!std::equal(recovered.begin(), recovered.end(),
                    samples.data() + size_t(i) * 21 + 5))
      throw std::runtime_error(
          "compact F5 recovery differs from original leaves");
    uint archive[10];
    std::copy(host.data() + size_t(i) * 14, host.data() + size_t(i) * 14 + 2,
              archive);
    std::copy(host.data() + size_t(i) * 14 + 5,
              host.data() + size_t(i) * 14 + 13, archive + 2);
    if (recover_fifth(archive, true) != recovered)
      throw std::runtime_error("archived F5 recovery mismatch");
    progress("Verified compact F5 recovery " + std::to_string(i + 1) + "/" +
             std::to_string(n));
  }
  // Compare every bitmap word, not merely proof recovery, against the old
  // leaf-based bitmap generator using the same independently validated rows.
  std::vector<uint> archive(size_t(n) * 10);
  for (uint i = 0; i < n; ++i) {
    std::copy(host.data() + size_t(i) * 14, host.data() + size_t(i) * 14 + 2,
              archive.data() + size_t(i) * 10);
    std::copy(host.data() + size_t(i) * 14 + 5,
              host.data() + size_t(i) * 14 + 13,
              archive.data() + size_t(i) * 10 + 2);
    if (yof(samples.data() + size_t(i) * 21) >> 30)
      throw std::runtime_error(
          "bitmap test samples must come from partition zero");
  }
  constexpr size_t words = size_t(c30::maps_per_partition) * 16384;
  Gpu<uint> archived(archive.size()), used((n + 31) / 32), maps_a(words),
      maps_b(words), different(1);
  archived.put(archive.data(), archive.size());
  ck(cudaMemset(used.p, 255, used.size * 4));
  maps_a.zero();
  maps_b.zero();
  different.zero();
  make_bitmaps<<<(n + 255) / 256, 256>>>(config, raw.p, n, 0, used.p, 0,
                                         maps_a.p, false);
  make_bitmaps<<<(n + 255) / 256, 256>>>(config, archived.p, n, 0, used.p, 0,
                                         maps_b.p, true);
  compare_words<<<(words + 255) / 256, 256>>>(maps_a.p, maps_b.p, words,
                                              different.p);
  synced();
  uint differs;
  different.get(&differs, 1);
  if (differs)
    throw std::runtime_error("compact bitmap differs from leaf-based bitmap");
  progress("Compact matching, exact tie recovery and bitmap equality verified");
}

int main(int argc, char **argv) {
#ifdef _WIN32
  // The bitmap stream on stdout is binary; text mode would rewrite 0x0A bytes.
  _setmode(_fileno(stdout), _O_BINARY);
#endif
  try {
    if (argc == 2 && std::string(argv[1]) == "--level") {
      std::printf("%u\n", c30::level);
      return 0;
    }
    if (argc != 5)
      throw std::runtime_error("usage: dgx-c" + std::to_string(c30::level) +
                               "-cuda <tables|bitmaps|vectors|compact-check|ram|ram-f1|ram-f2> "
                               "<scratch-directory> <plot-id-hex> <device>");
    std::string mode = argv[1];
    fs::path root = argv[2];
    auto config = config_for(argv[3]);
    plot_config = config;
    if (const char *fast = std::getenv("C30_FAST_SCRATCH")) {
      fast_scratch = fs::absolute(fs::path(fast) / argv[3]);
      fs::create_directories(fast_scratch);
    }
    if (const char *secondary = std::getenv("C30_FAST_SCRATCH_SECONDARY")) {
      if (fast_scratch.empty())
        throw std::runtime_error(
            "secondary NVMe scratch requires primary NVMe scratch");
      secondary_scratch = fs::absolute(fs::path(secondary) / argv[3]);
      if (secondary_scratch == fast_scratch)
        throw std::runtime_error("NVMe scratch directories must differ");
      fs::create_directories(secondary_scratch);
    }
    ck(cudaSetDevice(std::stoi(argv[4])));
    size_t free, total;
    ck(cudaMemGetInfo(&free, &total));
    if (free < (10ull << 30) && mode != "vectors")
      throw std::runtime_error("C" + std::to_string(c30::level) +
                               " plotting requires at least 10 GiB free CUDA memory");
    if (!fs::is_directory(root))
      throw std::runtime_error("scratch directory does not exist");
    progress("CUDA C" + std::to_string(c30::level) + " k32: " + std::to_string(free >> 20) +
             " MiB VRAM available");
    if (mode == "vectors")
      vectors(root, config);
    else if (mode == "compact-check") {
      vectors(root, config);
      compact_checks(root, config);
    } else if (mode == "ram" || mode == "ram-f1" || mode == "ram-f2") {
      if constexpr (c30::level != 30) {
        if (!secondary_scratch.empty()) {
          auto usable = [](const fs::path &path) {
            uint64_t available = fs::space(path).available;
            return available > (8ull << 30) ? available - (8ull << 30) : 0;
          };
          uint64_t primary = usable(fast_scratch), secondary = usable(secondary_scratch);
          if (!primary && !secondary)
            throw std::runtime_error("NVMe scratch has less than 8 GiB free headroom");
          primary_partitions = uint(primary * PARTS / (primary + secondary));
          progress("Scratch distribution: " + std::to_string(primary_partitions) +
                   "/256 primary NVMe partitions, remaining partitions on secondary");
        }
      }
      const char *budget = std::getenv("C30_MEMORY_MIB");
      if (!budget || !*budget)
        throw std::runtime_error("RAM mode needs C30_MEMORY_MIB");
      uint64_t mib = std::stoull(budget);
      if (mib < 256 || mib > (1ull << 30))
        throw std::runtime_error("invalid RAM budget");
      uint64_t available_kib = 0;
#ifdef _WIN32
      MEMORYSTATUSEX memory_status{};
      memory_status.dwLength = sizeof memory_status;
      if (GlobalMemoryStatusEx(&memory_status))
        available_kib = memory_status.ullAvailPhys >> 10;
#else
      std::ifstream meminfo("/proc/meminfo");
      std::string line;
      while (std::getline(meminfo, line)) {
        unsigned long long value;
        if (std::sscanf(line.c_str(), "MemAvailable: %llu kB", &value) == 1)
          available_kib = value;
      }
#endif
      if (!available_kib || mib + 6144 > available_kib / 1024)
        throw std::runtime_error("RAM budget must leave at least 6 GiB of "
                                 "currently available host memory for staging");
      for (const auto &path : {root, fast_scratch, secondary_scratch}) {
        if (path.empty())
          continue;
#ifdef _WIN32
        // Windows has no tmpfs; a RAM disk shows up as its own drive type.
        if (GetDriveTypeW(fs::absolute(path).root_path().c_str()) == DRIVE_RAMDISK)
          throw std::runtime_error("RAM-mode overflow must use a disk-backed "
                                   "filesystem, not a RAM disk");
#else
        struct statfs filesystem{};
        if (statfs(path.c_str(), &filesystem))
          throw std::runtime_error("cannot inspect spill filesystem");
        if (filesystem.f_type == 0x01021994 || filesystem.f_type == 0x858458f6)
          throw std::runtime_error("RAM-mode overflow must use a disk-backed "
                                   "filesystem, not tmpfs/ramfs");
#endif
      }
      auto marker_path = root / "ram-mode.started";
      if (fs::exists(marker_path) || done(root, 1))
        throw std::runtime_error("RAM mode requires fresh scratch; in-memory "
                                 "tables cannot resume after exit");
      std::ofstream(marker_path) << "compact-v2\n";
      ram_store = std::make_unique<c30::Store>(mib << 20);
      stream_bitmaps = mode == "ram" && std::getenv("C30_STREAM_BITMAPS");
      phase_one(root, config);
      if (mode == "ram-f1")
        return 0;
      for (uint t = 2; t <= 7; ++t) {
        forward(root, t);
        if (mode == "ram-f2")
          return 0;
      }
      if (stream_bitmaps) {
        for (uint p = 0; p < PARTS; ++p)
          stream_f7_count +=
              ram_store->size(part_path(root, 7, p)) / c30::packed_bytes[7];
        bitmaps(root, config);
        final_sort(root);
      } else {
        final_sort(root);
        bitmaps(root, config);
      }
    } else if (mode == "tables") {
      if (fs::exists(root / "ram-mode.started"))
        throw std::runtime_error("cannot resume RAM scratch as disk tables");
      if (!done(root, 1))
        phase_one(root, config);
      for (uint t = 2; t <= 7; ++t)
        if (!done(root, t))
          forward(root, t);
      if (!done(root, 8))
        final_sort(root);
    } else if (mode == "bitmaps") {
      if (!done(root, 9))
        bitmaps(root, config);
    } else
      throw std::runtime_error("unknown CUDA plotter operation");
    return 0;
  } catch (const std::exception &error) {
    std::fprintf(stderr, "C%u CUDA: %s\n", c30::level, error.what());
    return 1;
  }
}
