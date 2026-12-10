//! Hybrid Deferred Command-Stream Replay (`FOXHUNT_DEFERRED_MERGE`).
//!
//! Title worker threads record standard D3D12 draw/dispatch/state/barrier/copy
//! commands into a compact, zero-per-command-allocation `CmdStream` instead of
//! opening a separate host `ID3D12GraphicsCommandList` for each of the title's
//! ~205 per-frame command lists.
//!
//! - Rare external-SDK or diagnostic operations (`rt.rs`, `dlss.rs`, `fsr.rs`,
//!   `hudless.rs`, `sharpen.rs`, `passrec.rs`, `capture.rs`, `cardzones.rs`,
//!   planar depth-twin passes) call `HostList::materialize_direct()`, which
//!   lazily opens the list's own `ID3D12GraphicsCommandList`, replays everything
//!   recorded so far, and hands out the raw COM interface transparently.
//! - At `Host::submit`, consecutive deferred `HostList`s replay into a single
//!   pooled `ID3D12GraphicsCommandList`, folding adjacent `MergedBarriers` inline
//!   and eliding redundant cross-list `SetDescriptorHeaps`,
//!   `SetGraphics/ComputeRootSignature`, `SetPipelineState`, and
//!   `IASetPrimitiveTopology` calls while strictly preserving D3D12 per-list
//!   default state resets (`OMSetRenderTargets`, `OMSetStencilRef`,
//!   `OMSetBlendFactor`, `OMSetDepthBounds`).

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BOX, D3D12_CLEAR_FLAGS, D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_DEPTH_STENCIL_VIEW_DESC,
    D3D12_GPU_DESCRIPTOR_HANDLE, D3D12_INDEX_BUFFER_VIEW, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    D3D12_QUERY_TYPE, D3D12_RENDER_TARGET_VIEW_DESC, D3D12_RESOLVE_MODE_AVERAGE,
    D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_FLAGS, D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_BARRIER_TYPE_UAV,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_RESOURCE_UAV_BARRIER,
    D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_VERTEX_BUFFER_VIEW, D3D12_VIEWPORT, D3D12_WRITEBUFFERIMMEDIATE_PARAMETER,
    ID3D12CommandSignature, ID3D12DescriptorHeap, ID3D12GraphicsCommandList,
    ID3D12GraphicsCommandList7, ID3D12PipelineState, ID3D12QueryHeap, ID3D12Resource,
    ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

pub(crate) const NONE_IDX: u32 = u32::MAX;

#[derive(Clone, Copy)]
pub(crate) struct RtvSpec {
    pub(crate) res: u32, // NONE_IDX for typed null view
    pub(crate) desc: Option<D3D12_RENDER_TARGET_VIEW_DESC>,
}

#[derive(Clone, Copy)]
pub(crate) struct DsvSpec {
    pub(crate) res: u32,
    pub(crate) desc: Option<D3D12_DEPTH_STENCIL_VIEW_DESC>,
}

#[derive(Clone, Copy)]
pub(crate) enum LegacyBarrier {
    Transition {
        flags: D3D12_RESOURCE_BARRIER_FLAGS,
        res: u32,
        subresource: u32,
        before: D3D12_RESOURCE_STATES,
        after: D3D12_RESOURCE_STATES,
    },
    Uav {
        flags: D3D12_RESOURCE_BARRIER_FLAGS,
        res: u32, // NONE_IDX for null-resource global UAV barrier
    },
    Aliasing {
        flags: D3D12_RESOURCE_BARRIER_FLAGS,
        before: u32,
        after: u32,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum TexLoc {
    Subresource(u32),
    Placed(D3D12_PLACED_SUBRESOURCE_FOOTPRINT),
}

#[derive(Clone, Copy)]
pub(crate) struct TexCopySpec {
    pub(crate) dst_res: u32,
    pub(crate) dst_loc: TexLoc,
    pub(crate) dst_x: u32,
    pub(crate) dst_y: u32,
    pub(crate) dst_z: u32,
    pub(crate) src_res: u32,
    pub(crate) src_loc: TexLoc,
    pub(crate) src_box: Option<D3D12_BOX>,
}

#[derive(Clone, Copy)]
struct IndirectArgs {
    sig: u32,
    max: u32,
    arg_res: u32,
    arg_off: u64,
    cnt_res: u32,
    cnt_off: u64,
}

#[derive(Clone, Copy)]
struct CopyBufArgs {
    dst: u32,
    dst_off: u64,
    src: u32,
    src_off: u64,
    len: u64,
}

#[derive(Clone, Copy)]
struct ResolveRegionArgs {
    dst: u32,
    dst_sub: u32,
    src: u32,
    src_sub: u32,
    rect: RECT,
    format: i32,
}

#[derive(Clone, Copy)]
struct ResolveQueryArgs {
    heap: u32,
    query_type: i32,
    start: u32,
    count: u32,
    dst: u32,
    dst_off: u64,
}

#[derive(Clone, Copy)]
struct EnhancedArgs {
    g_start: u32,
    g_count: u32,
    b_start: u32,
    b_count: u32,
    t_start: u32,
    t_count: u32,
}

#[derive(Clone, Copy)]
struct ClearRtvArgs {
    rtv_idx: u32,
    color: [f32; 4],
    rect_start: u32,
    rect_count: u32,
}

#[derive(Clone, Copy)]
struct ClearDsvArgs {
    dsv_idx: u32,
    flags: i32,
    depth: f32,
    stencil: u8,
    rect_start: u32,
    rect_count: u32,
}

#[derive(Clone, Copy)]
enum CmdOp {
    SetDescriptorHeaps {
        h0: u32,
        h1: u32,
        count: u8,
    },
    SetRootSig {
        compute: bool,
        root: u32,
    },
    SetPipelineState(u32),
    SetRootAddr {
        compute: bool,
        kind: u8, // 0=SRV, 1=CBV, 2=UAV, 3=Table
        param: u32,
        gpu: u64,
    },
    SetRootConst {
        compute: bool,
        param: u32,
        value: u32,
        dest_offset: u32,
    },
    SetRootConsts {
        compute: bool,
        param: u32,
        start: u32,
        count: u32,
        dest_offset: u32,
    },
    IaTopology(i32),
    IaVertexBuffers {
        start_slot: u32,
        start: u32,
        count: u32,
    },
    IaIndexBuffer(D3D12_INDEX_BUFFER_VIEW),
    RsViewports {
        start: u32,
        count: u32,
    },
    RsScissors {
        start: u32,
        count: u32,
    },
    OmBlendFactor([f32; 4]),
    OmStencilRef(u32),
    OmDepthBounds {
        min: f32,
        max: f32,
    },
    OmRenderTargets {
        rtv_start: u32,
        rtv_count: u8,
        dsv_idx: u32,
    },
    DrawInstanced {
        count: u32,
        instances: u32,
        from: u32,
        first_instance: u32,
    },
    DrawIndexedInstanced {
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    },
    Dispatch {
        x: u32,
        y: u32,
        z: u32,
    },
    DispatchMesh {
        x: u32,
        y: u32,
        z: u32,
    },
    ExecuteIndirect(u32),
    ClearRtv(u32),
    ClearDsv(u32),
    CopyBufferRegion(u32),
    CopyResource {
        dst: u32,
        src: u32,
    },
    CopyTextureRegion(u32),
    ResolveSubresource {
        dst: u32,
        dst_sub: u32,
        src: u32,
        src_sub: u32,
        format: i32,
    },
    ResolveSubresourceRegion(u32),
    LegacyBarriers {
        start: u32,
        count: u32,
    },
    EnhancedBarriers(u32),
    BeginQuery {
        heap: u32,
        query_type: i32,
        index: u32,
    },
    EndQuery {
        heap: u32,
        query_type: i32,
        index: u32,
    },
    ResolveQueryData(u32),
    WriteBufferImmediate {
        start: u32,
        count: u32,
    },
}

const _: () = assert!(std::mem::size_of::<CmdOp>() <= 24);

/// Reusable per-`HostList` recorded command stream.
#[derive(Default)]
pub(crate) struct CmdStream {
    ops: Vec<CmdOp>,
    // Retained COM objects referenced by `ops` (kept alive until `clear()`).
    heaps: Vec<ID3D12DescriptorHeap>,
    roots: Vec<ID3D12RootSignature>,
    psos: Vec<ID3D12PipelineState>,
    resources: Vec<ID3D12Resource>,
    cmd_sigs: Vec<ID3D12CommandSignature>,
    query_heaps: Vec<ID3D12QueryHeap>,
    // Variable-length POD arenas (capacity reused across frames).
    u32s: Vec<u32>,
    vbvs: Vec<D3D12_VERTEX_BUFFER_VIEW>,
    viewports: Vec<D3D12_VIEWPORT>,
    rects: Vec<RECT>,
    rtvs: Vec<RtvSpec>,
    dsvs: Vec<DsvSpec>,
    clear_rtvs: Vec<ClearRtvArgs>,
    clear_dsvs: Vec<ClearDsvArgs>,
    legacy_barriers: Vec<LegacyBarrier>,
    enh_args: Vec<EnhancedArgs>,
    enh_globals: Vec<crate::barriers::Global>,
    enh_buffers: Vec<crate::barriers::Buffer>,
    enh_textures: Vec<crate::barriers::Texture>,
    indirects: Vec<IndirectArgs>,
    copy_bufs: Vec<CopyBufArgs>,
    tex_copies: Vec<TexCopySpec>,
    resolve_regions: Vec<ResolveRegionArgs>,
    resolve_queries: Vec<ResolveQueryArgs>,
    wbi_params: Vec<D3D12_WRITEBUFFERIMMEDIATE_PARAMETER>,
}

// SAFETY: All COM interfaces stored in `CmdStream` are free-threaded D3D12
// objects, and `CmdStream` is wrapped in `SingleOwner` on `HostList`.
unsafe impl Send for CmdStream {}

#[inline]
fn intern_com<T: Interface + Clone>(vec: &mut Vec<T>, obj: &T) -> u32 {
    let raw = obj.as_raw();
    if let Some(last) = vec.last()
        && last.as_raw() == raw
    {
        return (vec.len() - 1) as u32;
    }
    // Check last 4 entries (hot PSOs/roots/heaps/textures repeat rapidly).
    let start = vec.len().saturating_sub(4);
    for (offset, existing) in vec[start..].iter().enumerate() {
        if existing.as_raw() == raw {
            return (start + offset) as u32;
        }
    }
    let idx = vec.len() as u32;
    vec.push(obj.clone());
    idx
}

impl CmdStream {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[inline]
    pub(crate) fn op_count(&self) -> usize {
        self.ops.len()
    }

    /// True if the first op that touches the output merger is already an
    /// `OmRenderTargets` bind (so `ReplayState::begin_list` can skip an
    /// intermediate `OMSetRenderTargets(0, None, false, None)`).
    #[inline]
    fn binds_rt_before_use(&self) -> bool {
        for op in &self.ops {
            match op {
                CmdOp::OmRenderTargets { .. } => return true,
                CmdOp::DrawInstanced { .. }
                | CmdOp::DrawIndexedInstanced { .. }
                | CmdOp::Dispatch { .. }
                | CmdOp::DispatchMesh { .. }
                | CmdOp::ExecuteIndirect(_)
                | CmdOp::ClearRtv(_)
                | CmdOp::ClearDsv(_)
                | CmdOp::CopyBufferRegion(_)
                | CmdOp::CopyResource { .. }
                | CmdOp::CopyTextureRegion(_)
                | CmdOp::ResolveSubresource { .. }
                | CmdOp::ResolveSubresourceRegion(_) => return false,
                _ => {}
            }
        }
        false
    }

    pub(crate) fn clear(&mut self) {
        self.ops.clear();
        self.heaps.clear();
        self.roots.clear();
        self.psos.clear();
        self.resources.clear();
        self.cmd_sigs.clear();
        self.query_heaps.clear();
        self.u32s.clear();
        self.vbvs.clear();
        self.viewports.clear();
        self.rects.clear();
        self.rtvs.clear();
        self.dsvs.clear();
        self.clear_rtvs.clear();
        self.clear_dsvs.clear();
        self.legacy_barriers.clear();
        self.enh_args.clear();
        self.enh_globals.clear();
        self.enh_buffers.clear();
        self.enh_textures.clear();
        self.indirects.clear();
        self.copy_bufs.clear();
        self.tex_copies.clear();
        self.resolve_regions.clear();
        self.resolve_queries.clear();
        self.wbi_params.clear();
    }

    #[inline]
    pub(crate) fn set_descriptor_heaps(&mut self, heaps: &[Option<ID3D12DescriptorHeap>]) {
        let mut h = [NONE_IDX; 2];
        let mut count = 0u8;
        for slot in heaps {
            if let Some(heap) = slot
                && (count as usize) < 2
            {
                h[count as usize] = intern_com(&mut self.heaps, heap);
                count += 1;
            }
        }
        self.ops.push(CmdOp::SetDescriptorHeaps { h0: h[0], h1: h[1], count });
    }

    #[inline]
    pub(crate) fn set_root_signature(&mut self, compute: bool, root: &ID3D12RootSignature) {
        let idx = intern_com(&mut self.roots, root);
        self.ops.push(CmdOp::SetRootSig { compute, root: idx });
    }

    #[inline]
    pub(crate) fn set_pipeline_state(&mut self, pso: &ID3D12PipelineState) {
        let idx = intern_com(&mut self.psos, pso);
        self.ops.push(CmdOp::SetPipelineState(idx));
    }

    #[inline]
    pub(crate) fn set_root_addr(&mut self, compute: bool, kind: u8, param: u32, gpu: u64) {
        self.ops.push(CmdOp::SetRootAddr { compute, kind, param, gpu });
    }

    #[inline]
    pub(crate) fn set_root_const(&mut self, compute: bool, param: u32, value: u32, dest_offset: u32) {
        self.ops.push(CmdOp::SetRootConst { compute, param, value, dest_offset });
    }

    #[inline]
    pub(crate) fn set_root_consts(&mut self, compute: bool, param: u32, values: &[u32], dest_offset: u32) {
        if values.is_empty() {
            return;
        }
        if values.len() == 1 {
            self.ops.push(CmdOp::SetRootConst { compute, param, value: values[0], dest_offset });
            return;
        }
        let start = self.u32s.len() as u32;
        self.u32s.extend_from_slice(values);
        self.ops.push(CmdOp::SetRootConsts { compute, param, start, count: values.len() as u32, dest_offset });
    }

    #[inline]
    pub(crate) fn ia_set_primitive_topology(&mut self, topology: D3D_PRIMITIVE_TOPOLOGY) {
        self.ops.push(CmdOp::IaTopology(topology.0));
    }

    #[inline]
    pub(crate) fn ia_set_vertex_buffers(&mut self, start_slot: u32, views: &[D3D12_VERTEX_BUFFER_VIEW]) {
        if views.is_empty() {
            return;
        }
        let start = self.vbvs.len() as u32;
        self.vbvs.extend_from_slice(views);
        self.ops.push(CmdOp::IaVertexBuffers { start_slot, start, count: views.len() as u32 });
    }

    #[inline]
    pub(crate) fn ia_set_index_buffer(&mut self, view: D3D12_INDEX_BUFFER_VIEW) {
        self.ops.push(CmdOp::IaIndexBuffer(view));
    }

    #[inline]
    pub(crate) fn rs_set_viewports(&mut self, viewports: &[D3D12_VIEWPORT]) {
        let start = self.viewports.len() as u32;
        self.viewports.extend_from_slice(viewports);
        self.ops.push(CmdOp::RsViewports { start, count: viewports.len() as u32 });
    }

    #[inline]
    pub(crate) fn rs_set_scissor_rects(&mut self, rects: &[RECT]) {
        let start = self.rects.len() as u32;
        self.rects.extend_from_slice(rects);
        self.ops.push(CmdOp::RsScissors { start, count: rects.len() as u32 });
    }

    #[inline]
    pub(crate) fn om_set_blend_factor(&mut self, factor: Option<&[f32; 4]>) {
        self.ops.push(CmdOp::OmBlendFactor(factor.copied().unwrap_or([1.0; 4])));
    }

    #[inline]
    pub(crate) fn om_set_stencil_ref(&mut self, reference: u32) {
        self.ops.push(CmdOp::OmStencilRef(reference));
    }

    #[inline]
    pub(crate) fn om_set_depth_bounds(&mut self, min: f32, max: f32) {
        self.ops.push(CmdOp::OmDepthBounds { min, max });
    }

    pub(crate) fn om_set_render_targets(
        &mut self,
        rtvs: &[(Option<&ID3D12Resource>, Option<D3D12_RENDER_TARGET_VIEW_DESC>)],
        dsv: Option<(&ID3D12Resource, Option<D3D12_DEPTH_STENCIL_VIEW_DESC>)>,
    ) {
        let rtv_start = self.rtvs.len() as u32;
        for (res, desc) in rtvs {
            let res_idx = res.map_or(NONE_IDX, |r| intern_com(&mut self.resources, r));
            self.rtvs.push(RtvSpec { res: res_idx, desc: *desc });
        }
        let dsv_idx = match dsv {
            Some((res, desc)) => {
                let res_idx = intern_com(&mut self.resources, res);
                let idx = self.dsvs.len() as u32;
                self.dsvs.push(DsvSpec { res: res_idx, desc });
                idx
            }
            None => NONE_IDX,
        };
        self.ops.push(CmdOp::OmRenderTargets {
            rtv_start,
            rtv_count: rtvs.len() as u8,
            dsv_idx,
        });
    }

    #[inline]
    pub(crate) fn draw_instanced(&mut self, count: u32, instances: u32, from: u32, first_instance: u32) {
        self.ops.push(CmdOp::DrawInstanced { count, instances, from, first_instance });
    }

    #[inline]
    pub(crate) fn draw_indexed_instanced(
        &mut self,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        self.ops.push(CmdOp::DrawIndexedInstanced { indices, instances, first, base, first_instance });
    }

    #[inline]
    pub(crate) fn dispatch(&mut self, x: u32, y: u32, z: u32) {
        self.ops.push(CmdOp::Dispatch { x, y, z });
    }

    #[inline]
    pub(crate) fn dispatch_mesh(&mut self, x: u32, y: u32, z: u32) {
        self.ops.push(CmdOp::DispatchMesh { x, y, z });
    }

    pub(crate) fn execute_indirect(
        &mut self,
        sig: &ID3D12CommandSignature,
        max: u32,
        arg_res: &ID3D12Resource,
        arg_off: u64,
        cnt_res: Option<&ID3D12Resource>,
        cnt_off: u64,
    ) {
        let idx = self.indirects.len() as u32;
        let sig_i = intern_com(&mut self.cmd_sigs, sig);
        let arg_i = intern_com(&mut self.resources, arg_res);
        let cnt_i = cnt_res.map_or(NONE_IDX, |r| intern_com(&mut self.resources, r));
        self.indirects.push(IndirectArgs { sig: sig_i, max, arg_res: arg_i, arg_off, cnt_res: cnt_i, cnt_off });
        self.ops.push(CmdOp::ExecuteIndirect(idx));
    }

    pub(crate) fn clear_rtv(
        &mut self,
        res: &ID3D12Resource,
        desc: Option<D3D12_RENDER_TARGET_VIEW_DESC>,
        color: [f32; 4],
        rects: Option<&[RECT]>,
    ) {
        let res_idx = intern_com(&mut self.resources, res);
        let rtv_idx = self.rtvs.len() as u32;
        self.rtvs.push(RtvSpec { res: res_idx, desc });
        let (rect_start, rect_count) = match rects {
            Some(s) if !s.is_empty() => {
                let st = self.rects.len() as u32;
                self.rects.extend_from_slice(s);
                (st, s.len() as u32)
            }
            _ => (0, 0),
        };
        let idx = self.clear_rtvs.len() as u32;
        self.clear_rtvs.push(ClearRtvArgs { rtv_idx, color, rect_start, rect_count });
        self.ops.push(CmdOp::ClearRtv(idx));
    }

    pub(crate) fn clear_dsv(
        &mut self,
        res: &ID3D12Resource,
        desc: Option<D3D12_DEPTH_STENCIL_VIEW_DESC>,
        flags: D3D12_CLEAR_FLAGS,
        depth: f32,
        stencil: u8,
        rects: Option<&[RECT]>,
    ) {
        let res_idx = intern_com(&mut self.resources, res);
        let dsv_idx = self.dsvs.len() as u32;
        self.dsvs.push(DsvSpec { res: res_idx, desc });
        let (rect_start, rect_count) = match rects {
            Some(s) if !s.is_empty() => {
                let st = self.rects.len() as u32;
                self.rects.extend_from_slice(s);
                (st, s.len() as u32)
            }
            _ => (0, 0),
        };
        let idx = self.clear_dsvs.len() as u32;
        self.clear_dsvs.push(ClearDsvArgs {
            dsv_idx,
            flags: flags.0,
            depth,
            stencil,
            rect_start,
            rect_count,
        });
        self.ops.push(CmdOp::ClearDsv(idx));
    }

    pub(crate) fn copy_buffer_region(
        &mut self,
        dst: &ID3D12Resource,
        dst_off: u64,
        src: &ID3D12Resource,
        src_off: u64,
        len: u64,
    ) {
        let idx = self.copy_bufs.len() as u32;
        let dst_i = intern_com(&mut self.resources, dst);
        let src_i = intern_com(&mut self.resources, src);
        self.copy_bufs.push(CopyBufArgs { dst: dst_i, dst_off, src: src_i, src_off, len });
        self.ops.push(CmdOp::CopyBufferRegion(idx));
    }

    pub(crate) fn copy_resource(&mut self, dst: &ID3D12Resource, src: &ID3D12Resource) {
        let dst_i = intern_com(&mut self.resources, dst);
        let src_i = intern_com(&mut self.resources, src);
        self.ops.push(CmdOp::CopyResource { dst: dst_i, src: src_i });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn copy_texture_region(
        &mut self,
        dst: &ID3D12Resource,
        dst_loc: TexLoc,
        dst_x: u32,
        dst_y: u32,
        dst_z: u32,
        src: &ID3D12Resource,
        src_loc: TexLoc,
        src_box: Option<D3D12_BOX>,
    ) {
        let idx = self.tex_copies.len() as u32;
        let dst_res = intern_com(&mut self.resources, dst);
        let src_res = intern_com(&mut self.resources, src);
        self.tex_copies.push(TexCopySpec {
            dst_res,
            dst_loc,
            dst_x,
            dst_y,
            dst_z,
            src_res,
            src_loc,
            src_box,
        });
        self.ops.push(CmdOp::CopyTextureRegion(idx));
    }

    pub(crate) fn resolve_subresource(
        &mut self,
        dst: &ID3D12Resource,
        dst_sub: u32,
        src: &ID3D12Resource,
        src_sub: u32,
        format: DXGI_FORMAT,
    ) {
        let dst_i = intern_com(&mut self.resources, dst);
        let src_i = intern_com(&mut self.resources, src);
        self.ops.push(CmdOp::ResolveSubresource {
            dst: dst_i,
            dst_sub,
            src: src_i,
            src_sub,
            format: format.0,
        });
    }

    pub(crate) fn resolve_subresource_region(
        &mut self,
        dst: &ID3D12Resource,
        dst_sub: u32,
        src: &ID3D12Resource,
        src_sub: u32,
        rect: RECT,
        format: DXGI_FORMAT,
    ) {
        let idx = self.resolve_regions.len() as u32;
        let dst_i = intern_com(&mut self.resources, dst);
        let src_i = intern_com(&mut self.resources, src);
        self.resolve_regions.push(ResolveRegionArgs {
            dst: dst_i,
            dst_sub,
            src: src_i,
            src_sub,
            rect,
            format: format.0,
        });
        self.ops.push(CmdOp::ResolveSubresourceRegion(idx));
    }

    pub(crate) fn resource_barriers(&mut self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        if barriers.is_empty() {
            return;
        }
        let start = self.legacy_barriers.len() as u32;
        for b in barriers {
            // SAFETY: union variant matches `b.Type`; borrowed `pResource` COM pointers
            // are cloned via `ID3D12Resource::from_raw_borrowed` so we retain ownership.
            unsafe {
                if b.Type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION {
                    let t = &*b.Anonymous.Transition;
                    let res = t
                        .pResource
                        .as_ref()
                        .map_or(NONE_IDX, |r| intern_com(&mut self.resources, r));
                    self.legacy_barriers.push(LegacyBarrier::Transition {
                        flags: b.Flags,
                        res,
                        subresource: t.Subresource,
                        before: t.StateBefore,
                        after: t.StateAfter,
                    });
                } else if b.Type == D3D12_RESOURCE_BARRIER_TYPE_UAV {
                    let u = &*b.Anonymous.UAV;
                    let res = u
                        .pResource
                        .as_ref()
                        .map_or(NONE_IDX, |r| intern_com(&mut self.resources, r));
                    self.legacy_barriers.push(LegacyBarrier::Uav { flags: b.Flags, res });
                } else if b.Type == D3D12_RESOURCE_BARRIER_TYPE_ALIASING {
                    let a = &*b.Anonymous.Aliasing;
                    let before = a
                        .pResourceBefore
                        .as_ref()
                        .map_or(NONE_IDX, |r| intern_com(&mut self.resources, r));
                    let after = a
                        .pResourceAfter
                        .as_ref()
                        .map_or(NONE_IDX, |r| intern_com(&mut self.resources, r));
                    self.legacy_barriers.push(LegacyBarrier::Aliasing {
                        flags: b.Flags,
                        before,
                        after,
                    });
                }
            }
        }
        let count = self.legacy_barriers.len() as u32 - start;
        if count > 0 {
            self.ops.push(CmdOp::LegacyBarriers { start, count });
        }
    }

    pub(crate) fn enhanced_barriers(
        &mut self,
        globals: &[crate::barriers::Global],
        buffers: &[crate::barriers::Buffer],
        textures: &[crate::barriers::Texture],
    ) {
        if globals.is_empty() && buffers.is_empty() && textures.is_empty() {
            return;
        }
        let g_start = self.enh_globals.len() as u32;
        self.enh_globals.extend_from_slice(globals);
        let b_start = self.enh_buffers.len() as u32;
        self.enh_buffers.extend_from_slice(buffers);
        let t_start = self.enh_textures.len() as u32;
        self.enh_textures.extend_from_slice(textures);
        let idx = self.enh_args.len() as u32;
        self.enh_args.push(EnhancedArgs {
            g_start,
            g_count: globals.len() as u32,
            b_start,
            b_count: buffers.len() as u32,
            t_start,
            t_count: textures.len() as u32,
        });
        self.ops.push(CmdOp::EnhancedBarriers(idx));
    }

    #[inline]
    pub(crate) fn begin_query(&mut self, heap: &ID3D12QueryHeap, query_type: D3D12_QUERY_TYPE, index: u32) {
        let h = intern_com(&mut self.query_heaps, heap);
        self.ops.push(CmdOp::BeginQuery { heap: h, query_type: query_type.0, index });
    }

    #[inline]
    pub(crate) fn end_query(&mut self, heap: &ID3D12QueryHeap, query_type: D3D12_QUERY_TYPE, index: u32) {
        let h = intern_com(&mut self.query_heaps, heap);
        self.ops.push(CmdOp::EndQuery { heap: h, query_type: query_type.0, index });
    }

    pub(crate) fn resolve_query_data(
        &mut self,
        heap: &ID3D12QueryHeap,
        query_type: D3D12_QUERY_TYPE,
        start: u32,
        count: u32,
        dst: &ID3D12Resource,
        dst_off: u64,
    ) {
        let idx = self.resolve_queries.len() as u32;
        let h = intern_com(&mut self.query_heaps, heap);
        let d = intern_com(&mut self.resources, dst);
        self.resolve_queries.push(ResolveQueryArgs {
            heap: h,
            query_type: query_type.0,
            start,
            count,
            dst: d,
            dst_off,
        });
        self.ops.push(CmdOp::ResolveQueryData(idx));
    }

    pub(crate) fn write_buffer_immediate(&mut self, params: &[D3D12_WRITEBUFFERIMMEDIATE_PARAMETER]) {
        if params.is_empty() {
            return;
        }
        let start = self.wbi_params.len() as u32;
        self.wbi_params.extend_from_slice(params);
        self.ops.push(CmdOp::WriteBufferImmediate { start, count: params.len() as u32 });
    }

    /// Replays this stream into `(list, list7)`, updating cross-list state in `state`.
    /// Does NOT consume `self`, so title lists resubmitted without reset replay cleanly.
    pub(crate) fn replay(
        &self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        list7: &ID3D12GraphicsCommandList7,
        state: &mut ReplayState,
    ) {
        if self.ops.is_empty() {
            return;
        }
        let skip_rt_unbind = state.rt_bound && self.binds_rt_before_use();
        state.begin_list(list, list7, skip_rt_unbind);
        let mut rtv_handles = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); 8];
        for op in &self.ops {
            match *op {
                CmdOp::SetDescriptorHeaps { h0, h1, count } => {
                    let count = count as usize;
                    let raw0 = if count >= 1 { self.heaps[h0 as usize].as_raw() as usize } else { 0 };
                    let raw1 = if count >= 2 { self.heaps[h1 as usize].as_raw() as usize } else { 0 };
                    if state.should_bind_heaps(raw0, raw1, count as u8) {
                        let mut arr: [Option<ID3D12DescriptorHeap>; 2] = [None, None];
                        if count >= 1 {
                            arr[0] = Some(self.heaps[h0 as usize].clone());
                        }
                        if count >= 2 {
                            arr[1] = Some(self.heaps[h1 as usize].clone());
                        }
                        // SAFETY: open list and retained shader-visible heaps.
                        unsafe { list.SetDescriptorHeaps(&arr[..count]) };
                    }
                }
                CmdOp::SetRootSig { compute, root } => {
                    let r = &self.roots[root as usize];
                    if state.should_bind_root(compute, r.as_raw() as usize) {
                        // SAFETY: open list and retained root signature.
                        unsafe {
                            if compute {
                                list.SetComputeRootSignature(r);
                            } else {
                                list.SetGraphicsRootSignature(r);
                            }
                        }
                    }
                }
                CmdOp::SetPipelineState(pso) => {
                    let p = &self.psos[pso as usize];
                    if state.should_bind_pso(p.as_raw() as usize) {
                        // SAFETY: open list and retained PSO.
                        unsafe { list.SetPipelineState(p) };
                    }
                }
                CmdOp::SetRootAddr { compute, kind, param, gpu } => {
                    // SAFETY: open list with root signature already bound.
                    unsafe {
                        match (kind, compute) {
                            (0, false) => list.SetGraphicsRootShaderResourceView(param, gpu),
                            (0, true) => list.SetComputeRootShaderResourceView(param, gpu),
                            (1, false) => list.SetGraphicsRootConstantBufferView(param, gpu),
                            (1, true) => list.SetComputeRootConstantBufferView(param, gpu),
                            (2, false) => list.SetGraphicsRootUnorderedAccessView(param, gpu),
                            (2, true) => list.SetComputeRootUnorderedAccessView(param, gpu),
                            (3, false) => list.SetGraphicsRootDescriptorTable(param, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu }),
                            (3, true) => list.SetComputeRootDescriptorTable(param, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu }),
                            _ => {}
                        }
                    }
                }
                CmdOp::SetRootConst { compute, param, value, dest_offset } => {
                    // SAFETY: open list with root signature already bound.
                    unsafe {
                        if compute {
                            list.SetComputeRoot32BitConstant(param, value, dest_offset);
                        } else {
                            list.SetGraphicsRoot32BitConstant(param, value, dest_offset);
                        }
                    }
                }
                CmdOp::SetRootConsts { compute, param, start, count, dest_offset } => {
                    let s = &self.u32s[start as usize..(start + count) as usize];
                    // SAFETY: open list with root signature already bound; slice has `count` dwords.
                    unsafe {
                        if compute {
                            list.SetComputeRoot32BitConstants(param, count, s.as_ptr().cast(), dest_offset);
                        } else {
                            list.SetGraphicsRoot32BitConstants(param, count, s.as_ptr().cast(), dest_offset);
                        }
                    }
                }
                CmdOp::IaTopology(t) => {
                    if state.should_bind_topology(t) {
                        // SAFETY: open list.
                        unsafe { list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(t)) };
                    }
                }
                CmdOp::IaVertexBuffers { start_slot, start, count } => {
                    let views = &self.vbvs[start as usize..(start + count) as usize];
                    // SAFETY: open list; views name live host buffers kept by the HostList.
                    unsafe { list.IASetVertexBuffers(start_slot, Some(views)) };
                }
                CmdOp::IaIndexBuffer(view) => {
                    // SAFETY: open list; view names a live host buffer.
                    unsafe { list.IASetIndexBuffer(Some(&view)) };
                }
                CmdOp::RsViewports { start, count } => {
                    let vps = &self.viewports[start as usize..(start + count) as usize];
                    // SAFETY: open list.
                    unsafe { list.RSSetViewports(vps) };
                }
                CmdOp::RsScissors { start, count } => {
                    let rs = &self.rects[start as usize..(start + count) as usize];
                    // SAFETY: open list.
                    unsafe { list.RSSetScissorRects(rs) };
                }
                CmdOp::OmBlendFactor(factor) => {
                    state.blend_dirty = factor != [0.0; 4];
                    // SAFETY: open list; always pass a non-null 4-float array (NVIDIA's
                    // `nvwgf2umx.dll` dereferences `BlendFactor` unconditionally).
                    unsafe { list.OMSetBlendFactor(Some(&factor)) };
                }
                CmdOp::OmStencilRef(reference) => {
                    state.stencil_dirty = reference != 0;
                    // SAFETY: open list.
                    unsafe { list.OMSetStencilRef(reference) };
                }
                CmdOp::OmDepthBounds { min, max } => {
                    if state.depth_bounds_supported {
                        state.depth_bounds_dirty = min != 0.0 || max != 1.0;
                        // SAFETY: open list7 on device supporting depth bounds.
                        unsafe { list7.OMSetDepthBounds(min, max) };
                    }
                }
                CmdOp::OmRenderTargets { rtv_start, rtv_count, dsv_idx } => {
                    let n = (rtv_count as usize).min(rtv_handles.len());
                    for (slot, spec) in self.rtvs[rtv_start as usize..rtv_start as usize + n].iter().enumerate() {
                        let res = (spec.res != NONE_IDX).then(|| &self.resources[spec.res as usize]);
                        rtv_handles[slot] = host.rtv(slot as u32, res, spec.desc.as_ref());
                    }
                    let dsv = if dsv_idx != NONE_IDX {
                        let spec = &self.dsvs[dsv_idx as usize];
                        Some(host.dsv(&self.resources[spec.res as usize], spec.desc.as_ref()))
                    } else {
                        None
                    };
                    state.rt_bound = n > 0 || dsv.is_some();
                    // SAFETY: open list; handles were freshly created on this thread's target heaps.
                    unsafe {
                        list.OMSetRenderTargets(
                            n as u32,
                            (n > 0).then_some(rtv_handles.as_ptr()),
                            false,
                            dsv.as_ref().map(std::ptr::from_ref),
                        );
                    }
                }
                CmdOp::DrawInstanced { count, instances, from, first_instance } => {
                    // SAFETY: open list with pipeline & bindings set.
                    unsafe { list.DrawInstanced(count, instances, from, first_instance) };
                }
                CmdOp::DrawIndexedInstanced { indices, instances, first, base, first_instance } => {
                    // SAFETY: open list with pipeline & bindings set.
                    unsafe { list.DrawIndexedInstanced(indices, instances, first, base, first_instance) };
                }
                CmdOp::Dispatch { x, y, z } => {
                    // SAFETY: open list with compute pipeline & bindings set.
                    unsafe { list.Dispatch(x, y, z) };
                }
                CmdOp::DispatchMesh { x, y, z } => {
                    // SAFETY: open list7 with mesh pipeline & bindings set.
                    unsafe { list7.DispatchMesh(x, y, z) };
                }
                CmdOp::ExecuteIndirect(idx) => {
                    let a = self.indirects[idx as usize];
                    let cnt = (a.cnt_res != NONE_IDX).then(|| &self.resources[a.cnt_res as usize]);
                    // SAFETY: open list; command signature & buffers are retained.
                    unsafe {
                        list.ExecuteIndirect(
                            &self.cmd_sigs[a.sig as usize],
                            a.max,
                            &self.resources[a.arg_res as usize],
                            a.arg_off,
                            cnt,
                            a.cnt_off,
                        );
                    }
                }
                CmdOp::ClearRtv(idx) => {
                    let a = self.clear_rtvs[idx as usize];
                    let spec = &self.rtvs[a.rtv_idx as usize];
                    let rtv = host.rtv(0, Some(&self.resources[spec.res as usize]), spec.desc.as_ref());
                    let rects = (a.rect_count > 0)
                        .then(|| &self.rects[a.rect_start as usize..(a.rect_start + a.rect_count) as usize]);
                    // SAFETY: open list; fresh RTV on this thread's target heap.
                    unsafe { list.ClearRenderTargetView(rtv, &a.color, rects) };
                }
                CmdOp::ClearDsv(idx) => {
                    let a = self.clear_dsvs[idx as usize];
                    let spec = &self.dsvs[a.dsv_idx as usize];
                    let dsv = host.dsv(&self.resources[spec.res as usize], spec.desc.as_ref());
                    let rects = (a.rect_count > 0)
                        .then(|| &self.rects[a.rect_start as usize..(a.rect_start + a.rect_count) as usize]);
                    // SAFETY: open list; fresh DSV on this thread's target heap.
                    unsafe {
                        list.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAGS(a.flags), a.depth, a.stencil, rects);
                    }
                }
                CmdOp::CopyBufferRegion(idx) => {
                    let a = self.copy_bufs[idx as usize];
                    // SAFETY: open list and retained buffers.
                    unsafe {
                        list.CopyBufferRegion(
                            &self.resources[a.dst as usize],
                            a.dst_off,
                            &self.resources[a.src as usize],
                            a.src_off,
                            a.len,
                        );
                    }
                }
                CmdOp::CopyResource { dst, src } => {
                    // SAFETY: open list and retained resources.
                    unsafe {
                        list.CopyResource(&self.resources[dst as usize], &self.resources[src as usize]);
                    }
                }
                CmdOp::CopyTextureRegion(idx) => {
                    let c = self.tex_copies[idx as usize];
                    let to_loc = |res: &ID3D12Resource, loc: TexLoc| -> D3D12_TEXTURE_COPY_LOCATION {
                        match loc {
                            TexLoc::Subresource(sub) => D3D12_TEXTURE_COPY_LOCATION {
                                // SAFETY: borrowed COM pointer kept alive by `self.resources`.
                                pResource: unsafe { std::mem::transmute_copy(res) },
                                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
                            },
                            TexLoc::Placed(fp) => D3D12_TEXTURE_COPY_LOCATION {
                                // SAFETY: borrowed COM pointer kept alive by `self.resources`.
                                pResource: unsafe { std::mem::transmute_copy(res) },
                                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
                            },
                        }
                    };
                    let dst = to_loc(&self.resources[c.dst_res as usize], c.dst_loc);
                    let src = to_loc(&self.resources[c.src_res as usize], c.src_loc);
                    // SAFETY: open list and retained resources.
                    unsafe {
                        list.CopyTextureRegion(
                            &dst,
                            c.dst_x,
                            c.dst_y,
                            c.dst_z,
                            &src,
                            c.src_box.as_ref().map(std::ptr::from_ref),
                        );
                    }
                }
                CmdOp::ResolveSubresource { dst, dst_sub, src, src_sub, format } => {
                    // SAFETY: open list and retained textures.
                    unsafe {
                        list.ResolveSubresource(
                            &self.resources[dst as usize],
                            dst_sub,
                            &self.resources[src as usize],
                            src_sub,
                            DXGI_FORMAT(format),
                        );
                    }
                }
                CmdOp::ResolveSubresourceRegion(idx) => {
                    let a = self.resolve_regions[idx as usize];
                    // SAFETY: open list7 (inherits ID3D12GraphicsCommandList1) and retained textures.
                    unsafe {
                        list7.ResolveSubresourceRegion(
                            &self.resources[a.dst as usize],
                            a.dst_sub,
                            0,
                            0,
                            &self.resources[a.src as usize],
                            a.src_sub,
                            Some(&a.rect),
                            DXGI_FORMAT(a.format),
                            D3D12_RESOLVE_MODE_AVERAGE,
                        );
                    }
                }
                CmdOp::LegacyBarriers { start, count } => {
                    state.legacy_scratch.clear();
                    for b in &self.legacy_barriers[start as usize..(start + count) as usize] {
                        let raw = match *b {
                            LegacyBarrier::Transition { flags, res, subresource, before, after } => {
                                D3D12_RESOURCE_BARRIER {
                                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                                    Flags: flags,
                                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                            // SAFETY: borrowed pointer retained by `self.resources` for this call.
                                            pResource: if res != NONE_IDX {
                                                unsafe { std::mem::transmute_copy(&self.resources[res as usize]) }
                                            } else {
                                                std::mem::ManuallyDrop::new(None)
                                            },
                                            Subresource: subresource,
                                            StateBefore: before,
                                            StateAfter: after,
                                        }),
                                    },
                                }
                            }
                            LegacyBarrier::Uav { flags, res } => D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                Flags: flags,
                                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                        pResource: if res != NONE_IDX {
                                            unsafe { std::mem::transmute_copy(&self.resources[res as usize]) }
                                        } else {
                                            std::mem::ManuallyDrop::new(None)
                                        },
                                    }),
                                },
                            },
                            LegacyBarrier::Aliasing { flags, before, after } => D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                                Flags: flags,
                                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                    Aliasing: std::mem::ManuallyDrop::new(
                                        windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_ALIASING_BARRIER {
                                            pResourceBefore: if before != NONE_IDX {
                                                unsafe { std::mem::transmute_copy(&self.resources[before as usize]) }
                                            } else {
                                                std::mem::ManuallyDrop::new(None)
                                            },
                                            pResourceAfter: if after != NONE_IDX {
                                                unsafe { std::mem::transmute_copy(&self.resources[after as usize]) }
                                            } else {
                                                std::mem::ManuallyDrop::new(None)
                                            },
                                        },
                                    ),
                                },
                            },
                        };
                        state.legacy_scratch.push(raw);
                    }
                    // SAFETY: open list; all borrowed `pResource` pointers live in `self.resources`.
                    unsafe { list.ResourceBarrier(&state.legacy_scratch) };
                }
                CmdOp::EnhancedBarriers(idx) => {
                    let e = self.enh_args[idx as usize];
                    let g = &self.enh_globals[e.g_start as usize..(e.g_start + e.g_count) as usize];
                    let b = &self.enh_buffers[e.b_start as usize..(e.b_start + e.b_count) as usize];
                    let t = &self.enh_textures[e.t_start as usize..(e.t_start + e.t_count) as usize];
                    crate::barriers::record(list7, g, b, t);
                }
                CmdOp::BeginQuery { heap, query_type, index } => {
                    // SAFETY: open list and retained query heap.
                    unsafe { list.BeginQuery(&self.query_heaps[heap as usize], D3D12_QUERY_TYPE(query_type), index) };
                }
                CmdOp::EndQuery { heap, query_type, index } => {
                    // SAFETY: open list and retained query heap.
                    unsafe { list.EndQuery(&self.query_heaps[heap as usize], D3D12_QUERY_TYPE(query_type), index) };
                }
                CmdOp::ResolveQueryData(idx) => {
                    let q = self.resolve_queries[idx as usize];
                    // SAFETY: open list, retained query heap, and destination buffer.
                    unsafe {
                        list.ResolveQueryData(
                            &self.query_heaps[q.heap as usize],
                            D3D12_QUERY_TYPE(q.query_type),
                            q.start,
                            q.count,
                            &self.resources[q.dst as usize],
                            q.dst_off,
                        );
                    }
                }
                CmdOp::WriteBufferImmediate { start, count } => {
                    let slice = &self.wbi_params[start as usize..(start + count) as usize];
                    // SAFETY: open list7 (inherits ID3D12GraphicsCommandList2) with valid buffer addresses.
                    unsafe { list7.WriteBufferImmediate(count, slice.as_ptr(), None) };
                }
            }
        }
    }
}

/// Cross-list state tracker for merging multiple `CmdStream`s into one host
/// `ID3D12GraphicsCommandList`.
pub(crate) struct ReplayState {
    heaps: [usize; 2],
    heap_count: u8,
    gfx_root: usize,
    comp_root: usize,
    pso: usize,
    topology: i32,
    rt_bound: bool,
    blend_dirty: bool,
    stencil_dirty: bool,
    depth_bounds_dirty: bool,
    depth_bounds_supported: bool,
    started_any: bool,
    legacy_scratch: Vec<D3D12_RESOURCE_BARRIER>,
    pub(crate) heaps_elided: u32,
    pub(crate) roots_elided: u32,
    pub(crate) psos_elided: u32,
}

impl ReplayState {
    pub(crate) fn new(depth_bounds_supported: bool) -> Self {
        Self {
            heaps: [0; 2],
            heap_count: 0,
            gfx_root: 0,
            comp_root: 0,
            pso: 0,
            topology: 0,
            rt_bound: false,
            blend_dirty: false,
            stencil_dirty: false,
            depth_bounds_dirty: false,
            depth_bounds_supported,
            started_any: false,
            legacy_scratch: Vec::new(),
            heaps_elided: 0,
            roots_elided: 0,
            psos_elided: 0,
        }
    }

    #[inline]
    fn should_bind_heaps(&mut self, h0: usize, h1: usize, count: u8) -> bool {
        if self.heap_count == count && self.heaps == [h0, h1] {
            self.heaps_elided += 1;
            return false;
        }
        self.heaps = [h0, h1];
        self.heap_count = count;
        // Changing descriptor heaps requires rebinding directly-indexed root signatures.
        self.gfx_root = 0;
        self.comp_root = 0;
        true
    }

    #[inline]
    fn should_bind_root(&mut self, compute: bool, raw: usize) -> bool {
        let slot = if compute { &mut self.comp_root } else { &mut self.gfx_root };
        if *slot == raw {
            self.roots_elided += 1;
            return false;
        }
        *slot = raw;
        true
    }

    #[inline]
    fn should_bind_pso(&mut self, raw: usize) -> bool {
        if self.pso == raw {
            self.psos_elided += 1;
            return false;
        }
        self.pso = raw;
        true
    }

    #[inline]
    fn should_bind_topology(&mut self, topo: i32) -> bool {
        if self.topology == topo {
            return false;
        }
        self.topology = topo;
        true
    }

    /// Restores D3D12 command-list Reset() defaults between merged `HostList`s
    /// for any state that a subsequent list is legally allowed to omit setting.
    fn begin_list(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        list7: &ID3D12GraphicsCommandList7,
        skip_rt_unbind: bool,
    ) {
        if !self.started_any {
            self.started_any = true;
            return;
        }
        if self.rt_bound && !skip_rt_unbind {
            // SAFETY: open list; unbinds prior list's RTVs/DSV so compute/copy/UAV-only
            // lists never inherit stale render targets.
            unsafe { list.OMSetRenderTargets(0, None, false, None) };
            self.rt_bound = false;
        }
        if self.stencil_dirty {
            // SAFETY: open list; D3D12 Reset() default stencil ref is 0.
            unsafe { list.OMSetStencilRef(0) };
            self.stencil_dirty = false;
        }
        if self.blend_dirty {
            // SAFETY: open list; D3D12 Reset() default blend factor is [0, 0, 0, 0].
            // Always pass a non-null array pointer (`nvwgf2umx.dll` crashes on NULL).
            unsafe { list.OMSetBlendFactor(Some(&[0.0, 0.0, 0.0, 0.0])) };
            self.blend_dirty = false;
        }
        if self.depth_bounds_dirty && self.depth_bounds_supported {
            // SAFETY: open list7; D3D12 Reset() default depth bounds are [0.0, 1.0].
            unsafe { list7.OMSetDepthBounds(0.0, 1.0) };
            self.depth_bounds_dirty = false;
        }
    }
}

/// Persistent low-latency worker pool for parallel `CmdStream` replay inside
/// `Host::submit` (`FOXHUNT_PARALLEL_REPLAY`). Workers stay parked at 0% CPU
/// when idle and execute replayed command-list chunks concurrently with both
/// each other and `Host::submit`'s buffer-upload / snapshot stages.
pub(crate) const REPLAY_WORKERS: usize = 6;

struct ReplayPool {
    queue: std::sync::Mutex<std::collections::VecDeque<Box<dyn FnOnce() + Send + 'static>>>,
    cv: std::sync::Condvar,
}

impl ReplayPool {
    fn global() -> &'static Self {
        static POOL: std::sync::OnceLock<ReplayPool> = std::sync::OnceLock::new();
        POOL.get_or_init(|| {
            let pool = ReplayPool {
                queue: std::sync::Mutex::new(std::collections::VecDeque::with_capacity(32)),
                cv: std::sync::Condvar::new(),
            };
            // Pointer to OnceLock storage is not yet initialized inside `get_or_init`,
            // so we start workers in `spawn_once()` right below.
            pool
        })
    }

    fn ensure_started() -> &'static Self {
        let pool = Self::global();
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let pin_bg = crate::perf_flags::opt_replay_bg();
            for idx in 0..REPLAY_WORKERS {
                let _ = std::thread::Builder::new()
                    .name(format!("foxhunt-replay-{idx}"))
                    .spawn(move || {
                        if pin_bg {
                            crate::host::background_thread();
                        }
                        loop {
                            let task = {
                                let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if let Some(t) = q.pop_front() {
                                        break t;
                                    }
                                    q = pool.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                                }
                            };
                            task();
                        }
                    });
            }
        });
        pool
    }
}

/// Completion slot for one asynchronously replayed chunk.
pub(crate) struct ReplaySlot<T> {
    done: std::sync::Mutex<Option<T>>,
    cv: std::sync::Condvar,
}

impl<T: Send + 'static> ReplaySlot<T> {
    pub(crate) fn spawn(work: impl FnOnce() -> T + Send + 'static) -> std::sync::Arc<Self> {
        let slot = std::sync::Arc::new(Self {
            done: std::sync::Mutex::new(None),
            cv: std::sync::Condvar::new(),
        });
        let s = slot.clone();
        let pool = ReplayPool::ensure_started();
        {
            let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(Box::new(move || {
                let result = work();
                let mut guard = s.done.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(result);
                s.cv.notify_one();
            }));
        }
        pool.cv.notify_one();
        slot
    }

    pub(crate) fn wait(&self) -> T {
        let mut guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(val) = guard.take() {
                return val;
            }
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Partitions a slice of per-item op counts into `1..=max_chunks` contiguous
/// non-empty ranges targeting `chunk_ops` per chunk while keeping zero-op
/// barrier items attached to the chunk of the list they precede.
pub(crate) fn partition_replay_chunks(
    op_counts: &[usize],
    chunk_ops: usize,
    max_chunks: usize,
) -> Vec<std::ops::Range<usize>> {
    let n = op_counts.len();
    if n == 0 {
        return Vec::new();
    }
    let total: usize = op_counts.iter().sum();
    let max_chunks = max_chunks.max(1);
    if max_chunks == 1 || chunk_ops == 0 || total <= chunk_ops {
        return vec![0..n];
    }
    let desired = total.div_ceil(chunk_ops).min(max_chunks);
    let target = total.div_ceil(desired);
    let mut out = Vec::with_capacity(desired);
    let mut start = 0usize;
    let mut acc = 0usize;
    let mut has_nonzero = false;
    for (i, &ops) in op_counts.iter().enumerate() {
        acc += ops;
        if ops > 0 {
            has_nonzero = true;
        }
        // Only cut AFTER a non-zero (list) item, leaving at least 1 item for the next chunk.
        let remaining_chunks = desired - out.len();
        if remaining_chunks > 1 && has_nonzero && acc >= target && i + 1 < n {
            // Do not split if every remaining item is a zero-op barrier item.
            if op_counts[i + 1..].iter().any(|&x| x > 0) {
                out.push(start..i + 1);
                start = i + 1;
                acc = 0;
                has_nonzero = false;
            }
        }
    }
    if start < n {
        out.push(start..n);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_pool_runs_parallel_slots_and_returns_results() {
        let slots: Vec<_> = (0..8u32)
            .map(|i| ReplaySlot::spawn(move || i * i + 1))
            .collect();
        let results: Vec<u32> = slots.iter().map(|s| s.wait()).collect();
        assert_eq!(results, vec![1, 2, 5, 10, 17, 26, 37, 50]);
    }

    #[test]
    fn partition_replay_chunks_balances_and_keeps_barriers_attached() {
        // 0 = barrier item, >0 = list op count
        let ops = [0, 600, 700, 0, 800, 900, 0];
        let chunks = partition_replay_chunks(&ops, 1200, 4);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], 0..3); // [barrier, 600, 700] = 1300 ops
        assert_eq!(chunks[1], 3..7); // [barrier, 800, 900, trailing barrier] = 1700 ops

        // Small run stays single chunk
        assert_eq!(partition_replay_chunks(&[0, 400, 300], 1200, 4), vec![0..3]);
        // Single giant list cannot be split
        assert_eq!(partition_replay_chunks(&[0, 5000, 0], 1200, 4), vec![0..3]);
    }

    #[test]
    fn replay_state_deduplicates_heaps_roots_pso_and_invalidates_roots_on_heap_change() {
        let mut st = ReplayState::new(true);
        assert!(st.should_bind_heaps(0x100, 0x200, 2));
        assert!(!st.should_bind_heaps(0x100, 0x200, 2));
        assert_eq!(st.heaps_elided, 1);

        assert!(st.should_bind_root(false, 0xA00));
        assert!(!st.should_bind_root(false, 0xA00));
        assert!(st.should_bind_root(true, 0xB00));
        assert!(!st.should_bind_root(true, 0xB00));
        assert_eq!(st.roots_elided, 2);

        assert!(st.should_bind_pso(0xC00));
        assert!(!st.should_bind_pso(0xC00));
        assert_eq!(st.psos_elided, 1);

        assert!(st.should_bind_topology(4));
        assert!(!st.should_bind_topology(4));
        assert!(st.should_bind_topology(2));

        // Changing descriptor heaps must invalidate both graphics and compute root sig caches.
        assert!(st.should_bind_heaps(0x100, 0x300, 2));
        assert!(st.should_bind_root(false, 0xA00));
        assert!(st.should_bind_root(true, 0xB00));
    }

    #[test]
    fn cmd_stream_records_pod_ops_and_reuses_capacity_on_clear() {
        let mut s = CmdStream::default();
        assert!(s.is_empty());
        s.set_root_consts(false, 2, &[1, 2, 3, 4], 0);
        s.set_root_const(true, 0, 99, 1);
        s.ia_set_primitive_topology(D3D_PRIMITIVE_TOPOLOGY(4));
        s.om_set_stencil_ref(7);
        s.om_set_blend_factor(Some(&[0.5, 0.5, 0.5, 1.0]));
        s.om_set_depth_bounds(0.1, 0.9);
        s.draw_instanced(3, 1, 0, 0);
        s.draw_indexed_instanced(36, 2, 0, 0, 0);
        s.dispatch(8, 8, 1);
        s.dispatch_mesh(4, 1, 1);
        assert_eq!(s.ops.len(), 10);
        assert_eq!(s.u32s.len(), 4);
        let cap_ops = s.ops.capacity();
        let cap_u32 = s.u32s.capacity();
        s.clear();
        assert!(s.is_empty());
        assert_eq!(s.ops.capacity(), cap_ops);
        assert_eq!(s.u32s.capacity(), cap_u32);
    }
}
