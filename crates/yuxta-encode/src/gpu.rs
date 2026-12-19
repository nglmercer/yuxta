//! The zero-copy path: RGB surfaces on the GPU that the compositor copies
//! frames into, turned into NV12 by the GPU's video processor (`scale_vaapi`)
//! for the encoder. The CPU never touches a pixel.

use std::ffi::CStr;
use std::os::fd::BorrowedFd;
use std::ptr;

use anyhow::{Context as _, bail};
use ffmpeg_sys_next as ff;
use yuxta_core::GpuSurface;

use crate::check;

/// The DRM fourccs a compositor offers for screen copies, as FFmpeg names
/// the same byte order.
pub fn pixel_format(fourcc: u32) -> Option<ff::AVPixelFormat> {
    match &fourcc.to_le_bytes() {
        b"XR24" => Some(ff::AVPixelFormat::AV_PIX_FMT_BGR0),
        b"AR24" => Some(ff::AVPixelFormat::AV_PIX_FMT_BGRA),
        b"XB24" => Some(ff::AVPixelFormat::AV_PIX_FMT_RGB0),
        b"AB24" => Some(ff::AVPixelFormat::AV_PIX_FMT_RGBA),
        _ => None,
    }
}

pub struct Gpu {
    frames: *mut ff::AVBufferRef,
    surfaces: Vec<*mut ff::AVFrame>,
    /// The DMA-BUF views of `surfaces`, kept so their file descriptors stay open.
    mapped: Vec<*mut ff::AVFrame>,
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
    thumb_sink: *mut ff::AVFilterContext,
    thumb_frame: *mut ff::AVFrame,
    /// The last converted picture, NV12 on the GPU.
    pub out: *mut ff::AVFrame,
    /// Its luma, shrunk to [`crate::THUMB_W`] x [`crate::THUMB_H`] by the GPU.
    pub thumb: Vec<u8>,
}

impl Gpu {
    /// `count` RGB surfaces of `width` x `height` in `fourcc` on `device`,
    /// with a DMA-BUF for each.
    ///
    /// # Safety
    /// `device` must be a live VA-API device context.
    pub unsafe fn new(device: *mut ff::AVBufferRef, fourcc: u32, width: u32, height: u32, count: usize) -> anyhow::Result<(Self, Vec<GpuSurface>)> {
        let mut gpu = Self {
            frames: ptr::null_mut(),
            surfaces: Vec::new(),
            mapped: Vec::new(),
            graph: ptr::null_mut(),
            src: ptr::null_mut(),
            sink: ptr::null_mut(),
            thumb_sink: ptr::null_mut(),
            thumb_frame: ptr::null_mut(),
            out: ptr::null_mut(),
            thumb: Vec::new(),
        };
        let format =
            pixel_format(fourcc).with_context(|| format!("the compositor copies frames as {}, which the GPU path does not take", fourcc_name(fourcc)))?;
        let (w, h) = (i32::try_from(width)?, i32::try_from(height)?);
        let mut shared = Vec::with_capacity(count);
        // SAFETY: every pointer is checked after allocation, and Drop frees whatever was set.
        unsafe {
            gpu.frames = ff::av_hwframe_ctx_alloc(device);
            gpu.out = ff::av_frame_alloc();
            gpu.thumb_frame = ff::av_frame_alloc();
            if gpu.frames.is_null() || gpu.out.is_null() || gpu.thumb_frame.is_null() {
                bail!("out of memory allocating GPU surfaces");
            }
            let frames = &mut *((*gpu.frames).data as *mut ff::AVHWFramesContext);
            frames.format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            frames.sw_format = format;
            frames.width = w;
            frames.height = h;
            frames.initial_pool_size = i32::try_from(count)?;
            check(ff::av_hwframe_ctx_init(gpu.frames), "creating RGB surfaces on the GPU")?;
            for _ in 0..count {
                let surface = ff::av_frame_alloc();
                let mapped = ff::av_frame_alloc();
                gpu.surfaces.push(surface);
                gpu.mapped.push(mapped);
                if surface.is_null() || mapped.is_null() {
                    bail!("out of memory allocating GPU surfaces");
                }
                check(ff::av_hwframe_get_buffer(gpu.frames, surface, 0), "getting a GPU surface")?;
                (*mapped).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
                let flags = ff::AV_HWFRAME_MAP_READ as i32 | ff::AV_HWFRAME_MAP_WRITE as i32;
                check(ff::av_hwframe_map(mapped, surface, flags), "sharing a GPU surface as a DMA-BUF")?;
                let d = &*((*mapped).data[0] as *const ff::AVDRMFrameDescriptor);
                if d.nb_objects != 1 || d.nb_layers != 1 || d.layers[0].nb_planes != 1 {
                    bail!("the GPU surface has more than one plane");
                }
                let (object, layer) = (&d.objects[0], &d.layers[0]);
                let fd = BorrowedFd::borrow_raw(object.fd).try_clone_to_owned().context("sharing a GPU surface")?;
                shared.push(GpuSurface {
                    fd,
                    fourcc: layer.format,
                    modifier: object.format_modifier,
                    offset: u32::try_from(layer.planes[0].offset)?,
                    stride: u32::try_from(layer.planes[0].pitch)?,
                    width,
                    height,
                });
            }
            gpu.filters(w, h)?;
        }
        Ok((gpu, shared))
    }

    /// buffer -> split -> scale_vaapi (to NV12, BT.709, limited range) -> buffersink,
    /// and from the split a thumbnail: scale_vaapi -> hwdownload -> buffersink.
    unsafe fn filters(&mut self, w: i32, h: i32) -> anyhow::Result<()> {
        // SAFETY: the graph owns every filter context made in it, and Drop frees the graph.
        unsafe {
            self.graph = ff::avfilter_graph_alloc();
            if self.graph.is_null() {
                bail!("out of memory building the GPU color conversion");
            }
            let make = |filter: &CStr, name: &CStr| -> anyhow::Result<*mut ff::AVFilterContext> {
                let f = ff::avfilter_get_by_name(filter.as_ptr());
                if f.is_null() {
                    bail!("FFmpeg was built without the {} filter", filter.to_string_lossy());
                }
                let ctx = ff::avfilter_graph_alloc_filter(self.graph, f, name.as_ptr());
                if ctx.is_null() {
                    bail!("out of memory building the GPU color conversion");
                }
                Ok(ctx)
            };
            self.src = make(c"buffer", c"in")?;
            let params = ff::av_buffersrc_parameters_alloc();
            if params.is_null() {
                bail!("out of memory building the GPU color conversion");
            }
            (*params).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI as i32;
            (*params).width = w;
            (*params).height = h;
            (*params).time_base = ff::AVRational { num: 1, den: 1_000_000 };
            (*params).hw_frames_ctx = self.frames;
            let set = ff::av_buffersrc_parameters_set(self.src, params);
            ff::av_free(params.cast());
            check(set, "setting up the GPU color conversion")?;
            check(ff::avfilter_init_str(self.src, ptr::null()), "setting up the GPU color conversion")?;
            let split = make(c"split", c"split")?;
            check(ff::avfilter_init_str(split, c"2".as_ptr()), "setting up the GPU color conversion")?;
            let csc = make(c"scale_vaapi", c"csc")?;
            check(ff::avfilter_init_str(csc, c"format=nv12:out_color_matrix=bt709:out_range=tv".as_ptr()), "setting up the GPU color conversion")?;
            self.sink = make(c"buffersink", c"out")?;
            check(ff::avfilter_init_str(self.sink, ptr::null()), "setting up the GPU color conversion")?;
            let shrink = make(c"scale_vaapi", c"shrink")?;
            let size = std::ffi::CString::new(format!("w={}:h={}:format=nv12", crate::THUMB_W, crate::THUMB_H))?;
            check(ff::avfilter_init_str(shrink, size.as_ptr()), "setting up the GPU thumbnail")?;
            let download = make(c"hwdownload", c"download")?;
            check(ff::avfilter_init_str(download, ptr::null()), "setting up the GPU thumbnail")?;
            let nv12 = make(c"format", c"nv12")?;
            check(ff::avfilter_init_str(nv12, c"nv12".as_ptr()), "setting up the GPU thumbnail")?;
            self.thumb_sink = make(c"buffersink", c"thumb")?;
            check(ff::avfilter_init_str(self.thumb_sink, ptr::null()), "setting up the GPU thumbnail")?;
            for (a, pad, b) in [
                (self.src, 0, split),
                (split, 0, csc),
                (csc, 0, self.sink),
                (split, 1, shrink),
                (shrink, 0, download),
                (download, 0, nv12),
                (nv12, 0, self.thumb_sink),
            ] {
                check(ff::avfilter_link(a, pad, b, 0), "setting up the GPU color conversion")?;
            }
            check(ff::avfilter_graph_config(self.graph, ptr::null_mut()), "setting up the GPU color conversion")?;
        }
        Ok(())
    }

    /// Converts surface `index` into [`Gpu::out`].
    ///
    /// # Safety
    /// The compositor must have finished copying into the surface.
    pub unsafe fn convert(&mut self, index: usize, pts: i64) -> anyhow::Result<()> {
        let surface = *self.surfaces.get(index).context("no such GPU surface")?;
        // SAFETY: the clone is a new reference to a live surface, handed to the filter, which takes it.
        unsafe {
            let mut input = ff::av_frame_clone(surface);
            if input.is_null() {
                bail!("out of memory converting a frame");
            }
            (*input).pts = pts;
            let added = ff::av_buffersrc_add_frame(self.src, input);
            ff::av_frame_free(&mut input);
            check(added, "converting a frame on the GPU")?;
            ff::av_frame_unref(self.out);
            check(ff::av_buffersink_get_frame(self.sink, self.out), "converting a frame on the GPU")?;
            ff::av_frame_unref(self.thumb_frame);
            check(ff::av_buffersink_get_frame(self.thumb_sink, self.thumb_frame), "shrinking a frame on the GPU")?;
            let t = &*self.thumb_frame;
            self.thumb.clear();
            for y in 0..crate::THUMB_H {
                let row = t.data[0].add(y * usize::try_from(t.linesize[0])?);
                self.thumb.extend_from_slice(std::slice::from_raw_parts(row, crate::THUMB_W));
            }
        }
        Ok(())
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: each free function accepts null and nulls what it frees; mappings go before their surfaces.
        unsafe {
            for f in &mut self.mapped {
                ff::av_frame_free(f);
            }
            for f in &mut self.surfaces {
                ff::av_frame_free(f);
            }
            ff::av_frame_free(&mut self.out);
            ff::av_frame_free(&mut self.thumb_frame);
            ff::avfilter_graph_free(&mut self.graph);
            ff::av_buffer_unref(&mut self.frames);
        }
    }
}

pub fn fourcc_name(fourcc: u32) -> String {
    fourcc.to_le_bytes().iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourccs_match_ffmpeg_byte_order() {
        assert_eq!(pixel_format(u32::from_le_bytes(*b"XR24")), Some(ff::AVPixelFormat::AV_PIX_FMT_BGR0));
        assert_eq!(pixel_format(u32::from_le_bytes(*b"NV12")), None);
        assert_eq!(fourcc_name(u32::from_le_bytes(*b"XR24")), "XR24");
    }
}
