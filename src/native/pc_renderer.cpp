#include "yellowstone_pc_renderer.h"

#ifdef _WIN32

#include <algorithm>
#include <cstring>

namespace yellowstone::pc {

PcRenderer::~PcRenderer() {
    shutdown();
}

bool PcRenderer::initialize(const PcDeviceConfig& cfg) {
    shutdown();
    if (!device_.initialize(cfg)) {
        return false;
    }
    if (!vram_.initialize(&device_, cfg.vram_budget_cap_bytes)) {
        device_.shutdown();
        return false;
    }
    if (FAILED(device_.device()->CreateCommandAllocator(
            D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&upload_alloc_)))) {
        shutdown();
        return false;
    }
    if (FAILED(device_.device()->CreateCommandList(
            0, D3D12_COMMAND_LIST_TYPE_DIRECT, upload_alloc_.Get(), nullptr, IID_PPV_ARGS(&upload_list_)))) {
        shutdown();
        return false;
    }
    upload_list_->Close();
    upload_open_ = false;
    return true;
}

void PcRenderer::shutdown() {
    if (device_.is_initialized()) {
        device_.wait_idle();
    }
    upload_list_.Reset();
    upload_alloc_.Reset();
    upload_open_ = false;
    vram_.shutdown();
    device_.shutdown();
}

bool PcRenderer::ensure_upload_cmd_open() {
    if (upload_open_) {
        return true;
    }
    if (!upload_alloc_ || !upload_list_) {
        return false;
    }
    if (FAILED(upload_alloc_->Reset()) || FAILED(upload_list_->Reset(upload_alloc_.Get(), nullptr))) {
        return false;
    }
    upload_open_ = true;
    return true;
}

bool PcRenderer::create_and_upload_texture_2d(
    uint32_t width,
    uint32_t height,
    DXGI_FORMAT format,
    const uint8_t* linear_pixels,
    uint32_t src_row_pitch,
    uint32_t row_count,
    VramAllocation& out_tex) {
    if (!device_.is_initialized() || width == 0 || height == 0 || !linear_pixels || src_row_pitch == 0 || row_count == 0) {
        return false;
    }

    D3D12_RESOURCE_DESC desc{};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Alignment = 0;
    desc.Width = width;
    desc.Height = height;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.Format = format;
    desc.SampleDesc.Count = 1;
    desc.SampleDesc.Quality = 0;
    desc.Layout = D3D12_TEXTURE_LAYOUT_UNKNOWN; // Native PC GPU-optimal tiling!
    desc.Flags = D3D12_RESOURCE_FLAG_NONE;

    if (!vram_.allocate_resource(desc, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, out_tex)) {
        return false;
    }

    D3D12_PLACED_SUBRESOURCE_FOOTPRINT fp{};
    UINT num_rows = 0;
    UINT64 row_bytes = 0;
    UINT64 total_bytes = 0;
    device_.device()->GetCopyableFootprints(&desc, 0, 1, 0, &fp, &num_rows, &row_bytes, &total_bytes);

    UploadSlice slice{};
    if (!vram_.acquire_upload(total_bytes, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT, slice)) {
        vram_.free_resource(out_tex);
        return false;
    }

    const uint32_t rows_to_copy = std::min<uint32_t>(row_count, num_rows);
    const size_t copy_bytes = static_cast<size_t>(std::min<uint64_t>(src_row_pitch, row_bytes));
    for (uint32_t r = 0; r < rows_to_copy; ++r) {
        std::memcpy(
            slice.cpu_ptr + static_cast<size_t>(r) * fp.Footprint.RowPitch,
            linear_pixels + static_cast<size_t>(r) * src_row_pitch,
            copy_bytes);
    }

    if (!ensure_upload_cmd_open()) {
        vram_.free_resource(out_tex);
        return false;
    }

    D3D12_TEXTURE_COPY_LOCATION dst_loc{};
    dst_loc.pResource = out_tex.resource.Get();
    dst_loc.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    dst_loc.SubresourceIndex = 0;

    D3D12_TEXTURE_COPY_LOCATION src_loc{};
    src_loc.pResource = slice.resource;
    src_loc.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    src_loc.PlacedFootprint = fp;
    src_loc.PlacedFootprint.Offset = slice.offset;

    upload_list_->CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, nullptr);

    D3D12_RESOURCE_BARRIER barrier{};
    barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    barrier.Transition.pResource = out_tex.resource.Get();
    barrier.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
    barrier.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST;
    barrier.Transition.StateAfter = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    upload_list_->ResourceBarrier(1, &barrier);

    return true;
}

bool PcRenderer::create_and_upload_buffer(
    const void* data,
    uint64_t byte_size,
    D3D12_RESOURCE_STATES final_state,
    VramAllocation& out_buf) {
    if (!device_.is_initialized() || !data || byte_size == 0) {
        return false;
    }

    D3D12_RESOURCE_DESC desc{};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    desc.Width = byte_size;
    desc.Height = 1;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.Format = DXGI_FORMAT_UNKNOWN;
    desc.SampleDesc.Count = 1;
    desc.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    desc.Flags = D3D12_RESOURCE_FLAG_NONE;

    if (!vram_.allocate_resource(desc, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, out_buf)) {
        return false;
    }

    UploadSlice slice{};
    if (!vram_.acquire_upload(byte_size, 256ULL, slice)) {
        vram_.free_resource(out_buf);
        return false;
    }
    std::memcpy(slice.cpu_ptr, data, static_cast<size_t>(byte_size));

    if (!ensure_upload_cmd_open()) {
        vram_.free_resource(out_buf);
        return false;
    }

    upload_list_->CopyBufferRegion(out_buf.resource.Get(), 0, slice.resource, slice.offset, byte_size);

    if (final_state != D3D12_RESOURCE_STATE_COPY_DEST) {
        D3D12_RESOURCE_BARRIER barrier{};
        barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        barrier.Transition.pResource = out_buf.resource.Get();
        barrier.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        barrier.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_DEST;
        barrier.Transition.StateAfter = final_state;
        upload_list_->ResourceBarrier(1, &barrier);
    }
    return true;
}

uint64_t PcRenderer::flush_uploads(bool wait_gpu) {
    if (!upload_open_) {
        return device_.completed_direct_fence();
    }
    upload_list_->Close();
    upload_open_ = false;

    ID3D12CommandList* lists[1] = {upload_list_.Get()};
    device_.direct_queue()->ExecuteCommandLists(1, lists);
    const uint64_t fence = device_.signal_direct_fence();
    if (wait_gpu && fence != 0) {
        device_.wait_for_direct_fence(fence);
    }
    vram_.end_frame(fence, device_.completed_direct_fence());
    vram_.trim_vram();
    return fence;
}

} // namespace yellowstone::pc

#endif // _WIN32
