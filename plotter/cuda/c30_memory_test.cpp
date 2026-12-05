#include "c30_memory.hpp"
#include <cassert>
#include <random>
#include <unistd.h>

int main() {
  std::mt19937_64 random(918273);
  for (unsigned table = 1; table <= 8; ++table) {
    for (unsigned iteration = 0; iteration < 100000; ++iteration) {
      unsigned partition = random() % 256;
      std::array<uint32_t, 21> row{}, decoded{};
      for (auto &v : row)
        v = uint32_t(random());
      uint64_t y = (random() & ((1ull << 30) - 1)) | uint64_t(partition) << 30;
      row[0] = uint32_t(y);
      row[1] = uint32_t(y >> 32);
      if (table == 1)
        row[3] = row[2];
      if (table == 2) {
        row[4] = std::min(row[2], row[3]);
        row[5] = std::max(row[2], row[3]);
      }
      if (table == 3) {
        std::array<uint32_t, 2> a{std::min(row[2], row[3]),
                                  std::max(row[2], row[3])};
        std::array<uint32_t, 2> b{std::min(row[4], row[5]),
                                  std::max(row[4], row[5])};
        if (std::make_pair(a[1], a[0]) > std::make_pair(b[1], b[0]))
          std::swap(a, b);
        row[6] = a[0];
        row[7] = a[1];
        row[8] = b[0];
        row[9] = b[1];
      }
      if (table >= 2 && table <= 5) {
        unsigned meta = table == 2 ? 2 : table == 5 ? 3 : 4;
        unsigned offset =
            table <= 3 ? 2 + meta + (1u << (table - 1)) : 2 + meta;
        for (unsigned i = 0; i < (1u << (table - 2)); ++i)
          row[offset + i] &= (1u << 19) - 1;
      }
      if (table == 8)
        for (unsigned i = 2; i < 10; ++i)
          row[i] &= (1u << 19) - 1;
      if (table == 6) {
        row[5] &= 1;
        row[7] &= 1;
        row[8] &= (1 << c30::bucket_bits) - 1;
        row[10] &= 1;
        row[11] = 0;
      }
      if (table == 7) {
        row[0] = (row[0] & 0xffffff) | partition << 24;
        row[1] &= 3;
        row[3] &= (1u << (c30::pointer_bits - 32)) - 1;
      }
      std::array<uint8_t, 82> packed{};
      packed[0] = packed[c30::packed_bytes[table] + 1] = 0xa5;
      c30::pack(table, partition, row.data(), packed.data() + 1);
      c30::unpack(table, partition, packed.data() + 1, decoded.data());
      assert(std::equal(row.begin(), row.begin() + c30::raw_words[table],
                        decoded.begin()));
      assert(packed[0] == 0xa5 && packed[c30::packed_bytes[table] + 1] == 0xa5);
    }
  }
  char directory[] = "/tmp/c30-memory-test-XXXXXX";
  assert(mkdtemp(directory));
  std::string a = std::string(directory) + "/a",
              b = std::string(directory) + "/b";
  c30::Store store(2 << 20);
  store.create(a);
  store.create(b);
  std::vector<uint8_t> first(1500000), second(2300000),
      result(first.size() + second.size());
  for (auto &v : first)
    v = uint8_t(random());
  for (auto &v : second)
    v = uint8_t(random());
  store.append(a, first.data(), first.size());
  assert(store.written() == 0 && !std::filesystem::exists(a));
  store.append(b, second.data(), second.size());
  assert(store.written() == second.size());
  store.erase(a);
  store.append(b, first.data(),
               first.size()); // disk followed by newly free RAM
  store.read(b, 0, result.data(), result.size());
  assert(std::equal(second.begin(), second.end(), result.begin()));
  assert(
      std::equal(first.begin(), first.end(), result.begin() + second.size()));
  std::array<uint8_t, 10> boundary{};
  store.read(b, second.size() - 5, boundary.data(), boundary.size());
  assert(std::equal(boundary.begin(), boundary.end(),
                    result.begin() + second.size() - 5));
  bool rejected = false;
  try {
    store.read(b, result.size(), boundary.data(), 1);
  } catch (const std::runtime_error &) {
    rejected = true;
  }
  assert(rejected && store.peak() <= (2 << 20));
  store.erase(b);
  assert(store.resident() == 0 && !std::filesystem::exists(b));
  // Multiple output files share one hard cache budget while the next input
  // partition is detached and read asynchronously.
  std::vector<std::future<void>> writers;
  std::vector<std::string> paths;
  for (unsigned i = 0; i < 8; ++i) {
    paths.push_back(std::string(directory) + "/parallel-" + std::to_string(i));
    store.create(paths.back());
    writers.push_back(std::async(std::launch::async, [&, path = paths.back()] {
      store.append(path, first.data(), first.size());
      store.append(path, second.data(), second.size());
    }));
  }
  for (auto &writer : writers)
    writer.get();
  assert(store.resident() <= (2 << 20) && store.peak() <= (2 << 20));
  std::vector<std::future<c30::Store::Buffer>> readers;
  for (auto &path : paths)
    readers.push_back(store.prefetch(path));
  for (auto &reader : readers) {
    auto data = reader.get();
    assert(data.size == first.size() + second.size());
    assert(std::equal(first.begin(), first.end(), data.data.get()));
    assert(std::equal(second.begin(), second.end(),
                      data.data.get() + first.size()));
  }
  assert(store.resident() == 0);
  store.trim();
  // Repeated cross-thread allocation must reuse the same bounded arena,
  // including pages returned to the OS by trim().
  for (unsigned cycle = 0; cycle < 64; ++cycle) {
    store.create(a);
    std::async(std::launch::async, [&] {
      store.append(a, first.data(), first.size());
    }).get();
    auto data = store.prefetch(a).get();
    assert(data.size == first.size());
    assert(std::equal(first.begin(), first.end(), data.data.get()));
    assert(store.peak() <= (2 << 20) && store.resident() == 0);
    store.trim();
  }
  for (auto &path : paths)
    assert(!store.exists(path) && !std::filesystem::exists(path));
  std::filesystem::remove(directory);
  std::puts("800000 compact records and mixed RAM/spill storage verified");
}
