// Rust owns the device buffers, the stream and all temporary storage.
#include <cuda_runtime.h>
#include <cub/device/device_radix_sort.cuh>
#include <cuda/std/tuple>
#include <cstdint>
#include <type_traits>

namespace {
// Keep in sync with CubKeys in radix.rs.
enum class Keys : unsigned { Info, Fragments, Initial, Partition, AfterScatter };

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

template <typename Row>
int sort_rows(void *a, void *b, unsigned count, Keys keys, void *temp, size_t available,
              unsigned *errors, cudaStream_t stream, int *selected) {
    auto sort = [&](void *storage, size_t &bytes, cub::DoubleBuffer<Row> &buffers) {
        if constexpr (std::is_same_v<Row, uint4>) {
            const int begin = keys == Keys::AfterScatter ? 8 : 0;
            const int end = keys == Keys::Info ? 28 : 24;
            return cub::DeviceRadixSort::SortKeys(storage, bytes, buffers, count, Info{}, begin, end, stream);
        } else {
            const bool initial = keys == Keys::Initial;
            return cub::DeviceRadixSort::SortKeys(storage, bytes, buffers, count,
                                                  initial ? 32 : 0, initial ? 60 : 56, stream);
        }
    };
    cub::DoubleBuffer<Row> buffers(static_cast<Row *>(a), static_cast<Row *>(b));
    auto query = buffers;
    size_t required = 0;
    cudaError_t status = sort(nullptr, required, query);
    if (status != cudaSuccess) return status;
    // The caller may use its original sort only before any work is queued.
    if (required > available) return cudaSuccess;
    // The split high-digit histogram already validated every partition.
    if (keys != Keys::Partition && keys != Keys::AfterScatter) {
        check_width<<<(count + 255) / 256, 256, 0, stream>>>(buffers.Current(), count, keys, errors);
        status = cudaGetLastError();
        if (status != cudaSuccess) return status;
    }
    status = sort(temp, available, buffers);
    if (status == cudaSuccess) *selected = buffers.selector;
    return status;
}
} // namespace

extern "C" int dgx_cub_sort(void *a, void *b, unsigned count, unsigned kind,
                            void *temp, size_t available, unsigned *errors,
                            cudaStream_t stream, int *selected) {
    *selected = -1;
    const auto keys = static_cast<Keys>(kind);
    if (keys == Keys::Fragments || keys == Keys::Initial) {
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
                                    size_t available, unsigned *errors,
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
        *selected = buffers.selector ^ 1;
    }
    expand_initial<<<count / 256, 256, 0, stream>>>(
        buffers.Current(), reinterpret_cast<uint4 *>(buffers.Alternate()), count, errors);
    return cudaGetLastError();
}
