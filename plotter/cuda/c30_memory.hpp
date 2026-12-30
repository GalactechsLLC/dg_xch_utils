#pragma once

#include <algorithm>
#include <array>
#include <atomic>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <future>
#include <map>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#ifdef _WIN32
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#else
#include <sys/mman.h>
#endif
#include <vector>

// Lossless, partition-local storage. F1--F3 proof leaves can be recovered
// exactly from their unhashed metadata instead of storing a second copy.
#ifndef DGX_GH_LEVEL
#define DGX_GH_LEVEL 30
#endif
static_assert(DGX_GH_LEVEL >= 29 && DGX_GH_LEVEL <= 33);
namespace c30 {
constexpr unsigned level = DGX_GH_LEVEL;
constexpr unsigned bucket_bits = 51 - level;
constexpr unsigned bucket_shift = 38 - bucket_bits;
constexpr unsigned pointer_bits = 2 * bucket_bits;
constexpr unsigned maps_per_partition = 1u << (bucket_bits - 8);
// C30 keeps its measured layout. Other levels omit the known partition byte.
constexpr unsigned f7_y_bytes = level == 30 ? 4 : 3;
constexpr unsigned f7_point_bytes = (pointer_bits + 2 + 7) / 8;

constexpr unsigned raw_words[] = {0, 4, 7, 12, 11, 14, 12, 4, 10};
constexpr unsigned packed_bytes[] = {0, 8, 15, 25, 34, 39, level == 30 ? 28u : 27u, f7_y_bytes + f7_point_bytes, 23};

inline void put(uint8_t *p, uint64_t v, unsigned bytes) {
  for (unsigned i = 0; i < bytes; ++i)
    p[i] = uint8_t(v >> (8 * i));
}
inline uint64_t get(const uint8_t *p, unsigned bytes) {
  uint64_t v = 0;
  for (unsigned i = 0; i < bytes; ++i)
    v |= uint64_t(p[i]) << (8 * i);
  return v;
}
inline void canonical_pair(uint32_t *p) {
  if (p[0] > p[1])
    std::swap(p[0], p[1]);
}
inline void pack(unsigned table, unsigned partition, const uint32_t *r,
                 uint8_t *p) {
  uint64_t y = uint64_t(r[0]) | uint64_t(r[1]) << 32;
  if (table == 7) {
    uint64_t point = uint64_t(r[2]) | uint64_t(r[3]) << 32;
    if (r[1] > 3 || point >= (1ull << pointer_bits) || (r[0] >> 24) != partition)
      throw std::runtime_error("invalid compact F7 row");
    put(p, r[0], f7_y_bytes);
    put(p + f7_y_bytes, point | uint64_t(r[1]) << pointer_bits, f7_point_bytes);
    return;
  }
  if (y >> 30 != partition)
    throw std::runtime_error("compact row partition mismatch");
  put(p, y & ((1ull << 30) - 1), 4);
  if (table <= 5 || table == 8) {
    unsigned meta = table == 8   ? 0
                    : table == 1 ? 1
                    : table == 2 ? 2
                    : table == 5 ? 3
                                 : 4;
    std::memcpy(p + 4, r + 2, meta * 4);
    unsigned prefixes = table == 8 ? 8 : table == 1 ? 0 : 1u << (table - 2);
    unsigned offset = table <= 3 ? 2 + meta + (1u << (table - 1)) : 2 + meta;
    auto *bits = p + 4 + meta * 4;
    unsigned bytes = (prefixes * 19 + 7) / 8;
    std::memset(bits, 0, bytes);
    for (unsigned i = 0; i < prefixes; ++i) {
      if (r[offset + i] >= (1u << 19))
        throw std::runtime_error("compact prefix overflow");
      uint64_t v = uint64_t(r[offset + i]) << ((i * 19) % 8);
      unsigned start = i * 19 / 8, n = (19 + (i * 19) % 8 + 7) / 8;
      for (unsigned j = 0; j < n; ++j)
        bits[start + j] |= uint8_t(v >> (j * 8));
    }
    if (table == 4 || table == 5)
      put(bits + bytes, r[offset + prefixes], 4);
  } else {
    uint64_t a = uint64_t(r[4]) | uint64_t(r[5]) << 32;
    uint64_t b = uint64_t(r[6]) | uint64_t(r[7]) << 32;
    if (a >= (1ull << 33) || b >= (1ull << 33) || r[8] >= (1u << bucket_bits) ||
        r[10] > 1 || r[11])
      throw std::runtime_error("compact F6 field overflow");
    std::memcpy(p + 4, r + 2, 8);
    put(p + 12, a | uint64_t(r[10]) << 33, 5);
    put(p + 17, b, 5);
    put(p + 22, r[8], 3);
    // The maximum leaf's high byte occupies the unused high byte of y.
    p[3] |= uint8_t((r[9] >> 30) << 6);
    if constexpr (level == 30) {
      put(p + 25, r[9] & 0xffffff, 3);
      p[21] |= uint8_t(((r[9] >> 24) & 63) << 1);
    } else {
      // Use spare reference/bucket bits instead of a third max-leaf byte.
      put(p + 25, r[9] & 0xffff, 2);
      p[24] |= uint8_t(((r[9] >> 16) & 1) << 7);
      p[21] |= uint8_t(((r[9] >> 17) & 127) << 1);
      p[16] |= uint8_t(((r[9] >> 24) & 63) << 2);
    }
  }
}
inline void unpack(unsigned table, unsigned partition, const uint8_t *p,
                   uint32_t *r) {
  if (table == 7) {
    r[0] = uint32_t(get(p, f7_y_bytes)) | (f7_y_bytes == 3 ? partition << 24 : 0);
    uint64_t v = get(p + f7_y_bytes, f7_point_bytes);
    r[1] = uint32_t(v >> pointer_bits);
    v &= (1ull << pointer_bits) - 1;
    r[2] = uint32_t(v);
    r[3] = uint32_t(v >> 32);
    return;
  }
  uint64_t y = (get(p, 4) & ((1ull << 30) - 1)) | uint64_t(partition) << 30;
  r[0] = uint32_t(y);
  r[1] = uint32_t(y >> 32);
  if (table <= 5 || table == 8) {
    unsigned meta = table == 8   ? 0
                    : table == 1 ? 1
                    : table == 2 ? 2
                    : table == 5 ? 3
                                 : 4;
    std::memcpy(r + 2, p + 4, meta * 4);
    unsigned prefixes = table == 8 ? 8 : table == 1 ? 0 : 1u << (table - 2);
    unsigned offset = table <= 3 ? 2 + meta + (1u << (table - 1)) : 2 + meta;
    const auto *bits = p + 4 + meta * 4;
    for (unsigned i = 0; i < prefixes; ++i) {
      unsigned start = i * 19 / 8, n = (19 + (i * 19) % 8 + 7) / 8;
      r[offset + i] =
          uint32_t((get(bits + start, n) >> ((i * 19) % 8)) & ((1u << 19) - 1));
    }
    if (table == 4 || table == 5)
      r[offset + prefixes] = uint32_t(get(bits + (prefixes * 19 + 7) / 8, 4));
    if (table == 1)
      r[3] = r[2];
    if (table == 2) {
      r[4] = r[2];
      r[5] = r[3];
      canonical_pair(r + 4);
    }
    if (table == 3) {
      std::memcpy(r + 6, r + 2, 16);
      canonical_pair(r + 6);
      canonical_pair(r + 8);
      if (r[7] > r[9] || (r[7] == r[9] && r[6] > r[8])) {
        std::swap(r[6], r[8]);
        std::swap(r[7], r[9]);
      }
    }
  } else {
    std::memcpy(r + 2, p + 4, 8);
    uint64_t a = get(p + 12, 5), b = get(p + 17, 5) & ((1ull << 33) - 1);
    r[4] = uint32_t(a);
    r[5] = uint32_t((a >> 32) & 1);
    r[6] = uint32_t(b);
    r[7] = uint32_t(b >> 32);
    r[8] = uint32_t(get(p + 22, 3));
    if constexpr (level != 30)
      r[8] &= (1u << bucket_bits) - 1;
    if constexpr (level == 30) {
      r[9] = uint32_t(get(p + 25, 3)) | uint32_t((p[21] >> 1) & 63) << 24 |
             uint32_t(p[3] >> 6) << 30;
    } else {
      r[9] = uint32_t(get(p + 25, 2)) | uint32_t(p[24] >> 7) << 16 |
             uint32_t(p[21] >> 1) << 17 | uint32_t(p[16] >> 2) << 24 |
             uint32_t(p[3] >> 6) << 30;
    }
    r[10] = uint32_t((a >> 33) & 1);
    r[11] = 0;
  }
}

// A table consists of ordered, bounded segments. RAM segments are never
// flushed just to cross a phase boundary. Only overflow reaches the spill file.
// Consuming an input partition releases its RAM for the new output table.
class Store {
public:
  struct Buffer {
    std::unique_ptr<uint8_t[]> data;
    size_t size = 0;
  };

private:
  struct CloseFile {
    void operator()(FILE *f) const { std::fclose(f); }
  };
  struct Segment {
    uint8_t *memory = nullptr;
    size_t size = 0, capacity = 0;
    uint64_t offset = 0;
  };
  struct File {
    std::vector<Segment> segments;
    uint64_t size = 0, disk_size = 0;
  };
  std::map<std::string, File> files;
  uint64_t limit_;
  uint8_t *arena = nullptr;
  uint64_t next_chunk = 0;
  std::vector<uint8_t *> free_chunks;
  std::mutex arena_mutex;
  std::atomic<uint64_t> resident_{0}, peak_{0}, written_{0}, read_{0};
  mutable std::recursive_mutex directory_mutex;
  File &lookup(const std::string &path) {
    std::lock_guard<std::recursive_mutex> guard(directory_mutex);
    return files.at(path);
  }
  uint8_t *reserve_chunk() {
    std::lock_guard<std::mutex> guard(arena_mutex);
    uint8_t *memory;
    if (!free_chunks.empty()) {
      memory = free_chunks.back();
      free_chunks.pop_back();
    } else {
      if (next_chunk == limit_)
        return nullptr;
      memory = arena + next_chunk;
      next_chunk += chunk;
    }
    resident_ += chunk;
    peak_ = std::max(peak_.load(), resident_.load());
    return memory;
  }
  void release_memory(File &file) {
    std::lock_guard<std::mutex> guard(arena_mutex);
    for (auto &segment : file.segments) {
      if (segment.memory)
        free_chunks.push_back(segment.memory);
      segment.memory = nullptr;
      resident_ -= segment.capacity;
    }
    file.segments.clear();
  }
  static constexpr size_t chunk = 1 << 20;

public:
  // Reuse one fixed address range across worker threads. Allocating each
  // chunk through malloc lets per-thread arenas retain freed pages while
  // another thread allocates replacements, exceeding the logical budget.
  explicit Store(uint64_t limit) : limit_(limit / chunk * chunk) {
    free_chunks.reserve(limit_ / chunk);
    if (limit_) {
#ifdef _WIN32
      void *memory = VirtualAlloc(nullptr, limit_, MEM_RESERVE | MEM_COMMIT,
                                  PAGE_READWRITE);
      if (!memory)
        throw std::runtime_error("cannot reserve RAM table-cache arena");
#else
      void *memory = mmap(nullptr, limit_, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
      if (memory == MAP_FAILED)
        throw std::runtime_error("cannot reserve RAM table-cache arena");
#endif
      arena = static_cast<uint8_t *>(memory);
    }
  }
  ~Store() {
#ifdef _WIN32
    if (arena)
      VirtualFree(arena, 0, MEM_RELEASE);
#else
    if (arena)
      munmap(arena, limit_);
#endif
  }
  void trim() {
    std::lock_guard<std::mutex> guard(arena_mutex);
    std::sort(free_chunks.begin(), free_chunks.end());
    for (size_t start = 0; start < free_chunks.size();) {
      size_t end = start + 1;
      while (end < free_chunks.size() &&
             free_chunks[end] == free_chunks[end - 1] + chunk)
        ++end;
#ifdef _WIN32
      // Decommit and recommit: the physical pages go back to Windows and
      // the range reads as zeros again, as MADV_DONTNEED leaves it on Linux.
      if (!VirtualFree(free_chunks[start], (end - start) * chunk, MEM_DECOMMIT) ||
          !VirtualAlloc(free_chunks[start], (end - start) * chunk, MEM_COMMIT,
                        PAGE_READWRITE))
        throw std::runtime_error("cannot release unused RAM cache pages");
#else
      if (madvise(free_chunks[start], (end - start) * chunk, MADV_DONTNEED))
        throw std::runtime_error("cannot release unused RAM cache pages");
#endif
      start = end;
    }
  }
  uint64_t resident() const { return resident_; }
  uint64_t peak() const { return peak_; }
  uint64_t written() const { return written_; }
  uint64_t read_bytes() const { return read_; }
  bool exists(const std::string &path) const {
    std::lock_guard<std::recursive_mutex> guard(directory_mutex);
    return files.count(path);
  }
  uint64_t size(const std::string &path) const {
    std::lock_guard<std::recursive_mutex> guard(directory_mutex);
    return files.at(path).size;
  }
  void create(const std::string &path) {
    std::lock_guard<std::recursive_mutex> guard(directory_mutex);
    if (exists(path))
      erase(path);
    if (std::filesystem::exists(path))
      throw std::runtime_error("RAM scratch path already exists: " + path);
    files.emplace(path, File{});
  }
  void append(const std::string &path, const uint8_t *data, size_t size) {
    auto &file = lookup(path);
    while (size) {
      if (!file.segments.empty()) {
        auto &s = file.segments.back();
        if (s.memory && s.size < s.capacity) {
          size_t n = std::min(size, s.capacity - s.size);
          std::memcpy(s.memory + s.size, data, n);
          s.size += n;
          file.size += n;
          size -= n;
          data += n;
          continue;
        }
      }
      if (auto *memory = reserve_chunk()) {
        Segment s;
        s.memory = memory;
        s.capacity = chunk;
        try {
          file.segments.push_back(s);
        } catch (...) {
          std::lock_guard<std::mutex> guard(arena_mutex);
          free_chunks.push_back(memory);
          resident_ -= chunk;
          throw;
        }
      } else {
        std::unique_ptr<FILE, CloseFile> out(std::fopen(path.c_str(), "ab"));
        if (!out || std::fwrite(data, 1, size, out.get()) != size ||
            std::fflush(out.get()))
          throw std::runtime_error("RAM overflow write failed");
        if (!file.segments.empty() && !file.segments.back().memory)
          file.segments.back().size += size;
        else {
          Segment s;
          s.size = size;
          s.offset = file.disk_size;
          file.segments.push_back(std::move(s));
        }
        file.disk_size += size;
        file.size += size;
        written_ += size;
        return;
      }
    }
  }
  void read(const std::string &path, uint64_t offset, uint8_t *data,
            size_t size) {
    read_file(lookup(path), path, offset, data, size);
  }
  void read_file(const File &file, const std::string &path, uint64_t offset,
                 uint8_t *data, size_t size) {
    if (offset > file.size || size > file.size - offset)
      throw std::runtime_error("RAM table read outside bounds");
    std::unique_ptr<FILE, CloseFile> disk;
    for (auto &s : file.segments) {
      if (!size)
        break;
      if (offset >= s.size) {
        offset -= s.size;
        continue;
      }
      size_t n = std::min<uint64_t>(size, s.size - offset);
      if (s.memory)
        std::memcpy(data, s.memory + offset, n);
      else {
        if (!disk)
          disk.reset(std::fopen(path.c_str(), "rb"));
#ifdef _WIN32
        const bool lost = !disk || _fseeki64(disk.get(), s.offset + offset, SEEK_SET);
#else
        const bool lost = !disk || fseeko(disk.get(), s.offset + offset, SEEK_SET);
#endif
        if (lost ||
            std::fread(data, 1, n, disk.get()) != n)
          throw std::runtime_error("RAM overflow read failed");
        read_ += n;
      }
      data += n;
      size -= n;
      offset = 0;
    }
  }
  // Detach an immutable input partition before issuing asynchronous I/O.
  // Its RAM stays charged until the prefetch finishes and frees the segments.
  std::future<Buffer> prefetch(const std::string &path) {
    File detached;
    {
      std::lock_guard<std::recursive_mutex> guard(directory_mutex);
      auto found = files.find(path);
      if (found == files.end())
        throw std::runtime_error("missing prefetch partition");
      detached = std::move(found->second);
      files.erase(found);
    }
    return std::async(
        std::launch::async, [this, path, file = std::move(detached)]() mutable {
          Buffer result;
          try {
            result.size = file.size;
            result.data.reset(new uint8_t[result.size]);
            read_file(file, path, 0, result.data.get(), result.size);
          } catch (...) {
            release_memory(file);
            throw;
          }
          release_memory(file);
          if (file.disk_size)
            std::filesystem::remove(path);
          return result;
        });
  }
  void erase(const std::string &path) {
    std::lock_guard<std::recursive_mutex> guard(directory_mutex);
    auto found = files.find(path);
    if (found == files.end())
      return;
    release_memory(found->second);
    if (found->second.disk_size)
      std::filesystem::remove(path);
    files.erase(found);
  }
};
} // namespace c30
