// Rust owns the device buffers, the stream and all temporary storage.
#include <cuda_runtime.h>
#include <cub/device/device_radix_sort.cuh>
#include <cuda/std/tuple>
#include <cstdint>
#include <type_traits>

namespace {
// Keep in sync with CubKeys in radix.rs.
enum class Keys : unsigned {
    Info, Fragments, Initial, Partition, MatchedInfo, MatchedFragments, MatchedHigh, IndexedInitial,
    LocalFragments
};

struct Info {
    __host__ __device__ auto operator()(uint4 &row) const {
        return cuda::std::tie(row.z);
    }
};

template <typename Row>
__global__ void check_width(const Row *rows, unsigned count, Keys keys, unsigned *errors) {
    unsigned i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < count) {
        bool invalid;
        if constexpr (std::is_same_v<Row, uint4>) {
            invalid = rows[i].z >= (1u << 28);
        } else if (keys == Keys::Initial) {
            invalid = static_cast<unsigned>(rows[i]) >= (1u << 28) || rows[i] >= (1ull << 60);
        } else {
            invalid = rows[i] >= (1ull << 56);
        }
        if (invalid) atomicOr(errors, 1u);
    }
}

// CUB sorted the high 32 bits of each 56-bit fragment. A thread ranks
// its fragment within the equal-prefix run. Ties keep their original order.
// Never write a partial rank. A long run requests a full sort on the host
// and leaves the prefix-sorted source available for that retry.
__global__ void rank_fragments(const uint64_t *__restrict__ input,
                               uint64_t *__restrict__ output, unsigned count,
                               unsigned *errors) {
    constexpr unsigned limit = 16;
    constexpr unsigned retry = 2; // LOCAL_T3_RETRY in radix.rs
    const unsigned i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i >= count) return;
    const uint64_t value = input[i];
    const uint64_t prefix = value >> 24;
    unsigned rank = i;
    for (unsigned j = i; j > 0;) {
        const uint64_t other = input[--j];
        if ((other >> 24) != prefix) break;
        if (i - j == limit) {
            atomicOr(errors, retry);
            return;
        }
        rank -= other > value;
    }
    for (unsigned j = i + 1; j < count; ++j) {
        const uint64_t other = input[j];
        if ((other >> 24) != prefix) break;
        if (j - i == limit) {
            atomicOr(errors, retry);
            return;
        }
        rank += other < value;
    }
    output[rank] = value;
}

template <typename Row>
int sort_rows(void *a, void *b, unsigned count, Keys keys, void *temp, size_t available,
              unsigned *errors, cudaStream_t stream, int *selected) {
    auto sort = [&](void *storage, size_t &bytes, cub::DoubleBuffer<Row> &buffers) {
        if constexpr (std::is_same_v<Row, uint4>) {
            const int begin = keys == Keys::MatchedHigh ? 24 : 0;
            const int end = keys == Keys::Partition ? 24 : 28;
            return cub::DeviceRadixSort::SortKeys(storage, bytes, buffers, count, Info{}, begin, end, stream);
        } else {
            const bool initial = keys == Keys::Initial || keys == Keys::IndexedInitial;
            const int begin = initial ? 32 : (keys == Keys::LocalFragments ? 24 : 0);
            return cub::DeviceRadixSort::SortKeys(storage, bytes, buffers, count,
                                                  begin, initial ? 60 : 56, stream);
        }
    };
    cub::DoubleBuffer<Row> buffers(static_cast<Row *>(a), static_cast<Row *>(b));
    auto query = buffers;
    size_t required = 0;
    cudaError_t status = sort(nullptr, required, query);
    if (status != cudaSuccess) return status;
    // The caller may use its original sort only before any work is queued.
    if (required > available) return cudaSuccess;
    if constexpr (std::is_same_v<Row, uint64_t>) {
        if (keys == Keys::LocalFragments) {
            // Both the fast path and a possible full retry must fit before
            // the first pass can overwrite the original input.
            query = buffers;
            size_t full = 0;
            status = cub::DeviceRadixSort::SortKeys(nullptr, full, query, count, 0, 56, stream);
            if (status != cudaSuccess || full > available) return status;
        }
    }
    // The matcher validates all emitted rows before either partition pass.
    // The packed index kernel checks both initial fields before matching.
    if (keys == Keys::Info || keys == Keys::Fragments || keys == Keys::Initial) {
        check_width<<<(count + 255) / 256, 256, 0, stream>>>(buffers.Current(), count, keys, errors);
        status = cudaGetLastError();
        if (status != cudaSuccess) return status;
    }
    status = sort(temp, available, buffers);
    if (status != cudaSuccess) return status;
    if constexpr (std::is_same_v<Row, uint64_t>) {
        if (keys == Keys::LocalFragments) {
            rank_fragments<<<1 + (count - 1) / 256, 256, 0, stream>>>(
                buffers.Current(), buffers.Alternate(), count, errors);
            *selected = buffers.selector ^ 1;
            return cudaGetLastError();
        }
    }
    *selected = buffers.selector;
    return status;
}
} // namespace

extern "C" int dgx_cub_sort(void *a, void *b, unsigned count, unsigned kind,
                            void *temp, size_t available, unsigned *errors,
                            cudaStream_t stream, int *selected) {
    *selected = -1;
    const auto keys = static_cast<Keys>(kind);
    if (keys == Keys::Fragments || keys == Keys::MatchedFragments || keys == Keys::LocalFragments ||
        keys == Keys::Initial || keys == Keys::IndexedInitial) {
        return sort_rows<uint64_t>(a, b, count, keys, temp, available, errors, stream, selected);
    }
    return sort_rows<uint4>(a, b, count, keys, temp, available, errors, stream, selected);
}

namespace {
__global__ void expand_initial(const uint64_t *packed, uint4 *full,
                               unsigned count, unsigned *errors) {
    unsigned i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < count) {
        uint64_t pair = packed[i];
        unsigned x = static_cast<unsigned>(pair);
        unsigned info = static_cast<unsigned>(pair >> 32);
        if (info >= (1u << 28) || x >= (1u << 28)) atomicOr(errors, 1u);
        full[i] = make_uint4(x, 0, info, 0);
    }
}
} // namespace

// T0 is generated directly as [x, info]. The upper half of A is idle
// until expansion, so no sort stage touches a prior plot's payload.
extern "C" int dgx_cub_sort_initial(void *a, void *b, unsigned count,
                                    size_t available, unsigned keep_packed, unsigned *errors,
                                    cudaStream_t stream, int *selected) {
    if (count == 0 || count > (1u << 28) || count % 256 != 0) {
        return cudaErrorInvalidValue;
    }
    cub::DoubleBuffer<uint64_t> buffers(static_cast<uint64_t *>(a),
                                        static_cast<uint64_t *>(b));
    auto query = buffers;
    size_t required = 0;
    auto status = cub::DeviceRadixSort::SortKeys(nullptr, required, query,
                                                 count, 32, 60, stream);
    if (status != cudaSuccess) return status;
    // Expansion alone leaves unsorted full rows in B for the Rust sorter.
    *selected = -1;
    if (available != 0 && required <= available) {
        void *temp = static_cast<uint64_t *>(a) + count;
        status = cub::DeviceRadixSort::SortKeys(temp, available, buffers,
                                                count, 32, 60, stream);
        if (status != cudaSuccess) return status;
        // The packed T0 index builder checks both fields in place.
        if (keep_packed) {
            *selected = buffers.selector;
            return cudaSuccess;
        }
        *selected = buffers.selector ^ 1;
    }
    expand_initial<<<count / 256, 256, 0, stream>>>(
        buffers.Current(), reinterpret_cast<uint4 *>(buffers.Alternate()), count, errors);
    return cudaGetLastError();
}
