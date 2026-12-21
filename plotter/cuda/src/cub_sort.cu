// Optional full-workspace radix sort. Rust retains ownership of both
// device tables, the stream and all temporary storage.
#include <cuda_runtime.h>
#include <cub/device/device_radix_sort.cuh>
#include <cuda/std/tuple>
#include <cstdint>
#include <type_traits>

namespace {
struct Info {
    __host__ __device__ auto operator()(uint4 &row) const {
        return cuda::std::tie(row.z);
    }
};

template <typename Row>
__global__ void check_width(const Row *rows, unsigned count, unsigned *errors) {
    unsigned i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < count) {
        bool invalid;
        if constexpr (std::is_same_v<Row, uint4>) {
            invalid = rows[i].z >= (1u << 28);
        } else {
            invalid = rows[i] >= (1ull << 56);
        }
        if (invalid) atomicOr(errors, 1u);
    }
}

template <typename Row>
int sort_rows(void *a, void *b, unsigned count, void *temp, size_t available,
              unsigned *errors, cudaStream_t stream, int *selected) {
    auto sort = [&](void *storage, size_t &bytes, cub::DoubleBuffer<Row> &buffers) {
        if constexpr (std::is_same_v<Row, uint4>) {
            return cub::DeviceRadixSort::SortKeys(storage, bytes, buffers, count, Info{}, 0, 28, stream);
        } else {
            return cub::DeviceRadixSort::SortKeys(storage, bytes, buffers, count, 0, 56, stream);
        }
    };
    cub::DoubleBuffer<Row> buffers(static_cast<Row *>(a), static_cast<Row *>(b));
    auto query = buffers;
    size_t required = 0;
    cudaError_t status = sort(nullptr, required, query);
    if (status != cudaSuccess) return status;
    // The caller may use its original sort only before any work is queued.
    if (required > available) return cudaSuccess;
    check_width<<<(count + 255) / 256, 256, 0, stream>>>(buffers.Current(), count, errors);
    status = cudaGetLastError();
    if (status != cudaSuccess) return status;
    status = sort(temp, available, buffers);
    if (status == cudaSuccess) *selected = buffers.selector;
    return status;
}
} // namespace

extern "C" int dgx_cub_sort(void *a, void *b, unsigned count, unsigned fragments,
                            void *temp, size_t available, unsigned *errors,
                            cudaStream_t stream, int *selected) {
    *selected = -1;
    if (fragments) {
        return sort_rows<uint64_t>(a, b, count, temp, available, errors, stream, selected);
    }
    return sort_rows<uint4>(a, b, count, temp, available, errors, stream, selected);
}
