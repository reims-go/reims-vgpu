//! One texture array per sequence and a staging texture shared by its landings.
//! D3D holds queued resources until completion. A timeout retires the pool, and no pending
//! command can touch a guest pointer.

use super::*;
use crate::core::device_wait::{DEVICE_WAIT, poll_until};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use zerocopy::{Immutable, IntoBytes};

pub(super) struct Pool {
    gpu: Arc<Device>,
    decoder: ID3D11VideoDecoder,
    texture: ID3D11Texture2D,
    views: Vec<ID3D11VideoDecoderOutputView>,
    staging: Mutex<ID3D11Texture2D>,
    busy: AtomicU32,
    failed: AtomicBool,
    feedback: AtomicU32,
    pub(super) size: [u32; 2],
    pub(super) depth: u8,
    height: u32,
}

impl Pool {
    pub(super) fn new(
        gpu: &Arc<Device>,
        profile: Profile,
        size: [u32; 2],
        refs: usize,
    ) -> Result<Arc<Self>, Error> {
        let supported = gpu.support.iter().any(|s| {
            s.codec == profile.codec
                && (if profile.depth == 8 { s.eight } else { s.ten })
                && size
                    .into_iter()
                    .zip(s.max)
                    .all(|(n, max)| n > 0 && n <= max)
        });
        if !supported {
            return Err(Error::Unsupported("size or depth outside adapter limits"));
        }
        // A small AV1 or VP9 frame still names its exact size in the picture parameters.
        // Some hardware only opens a decoder of at least 128x128.
        let room = if matches!(profile.codec, Codec::Av1 | Codec::Vp9) {
            size.map(|n| n.max(128).next_multiple_of(2))
        } else {
            size
        };
        let desc = profile.desc(room);
        let config = gpu.config(profile, room)?;
        let count = (refs + 1 + SPARES).max(usize::from(config.ConfigMinRenderTargetBuffCount));
        if count > 32 {
            return Err(Error::Invalid("too many decoder surfaces"));
        }
        let align = if matches!(profile.codec, Codec::Hevc | Codec::Av1) {
            128
        } else {
            16
        };
        let mut td = D3D11_TEXTURE2D_DESC {
            Width: room[0].next_multiple_of(align),
            Height: room[1].next_multiple_of(align),
            MipLevels: 1,
            ArraySize: count as u32,
            Format: desc.OutputFormat,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            ..Default::default()
        };
        let (mut texture, mut staging) = (None, None);
        let mut views = Vec::with_capacity(count);
        // SAFETY: the config and desc are a pair from this adapter. Both textures have one mip
        // and the same dimensions and format. Each view names one in-range array slice.
        unsafe {
            let decoder = gpu.video.CreateVideoDecoder(&desc, &config)?;
            gpu.device.CreateTexture2D(&td, None, Some(&mut texture))?;
            let texture = texture.ok_or(Error::Invalid("no decoder texture"))?;
            for index in 0..td.ArraySize {
                let mut view = None;
                let vd = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                    DecodeProfile: profile.guid,
                    ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VDOV { ArraySlice: index },
                    },
                };
                gpu.video
                    .CreateVideoDecoderOutputView(&texture, &vd, Some(&mut view))?;
                views.push(view.ok_or(Error::Invalid("no output view"))?);
            }
            td.ArraySize = 1;
            td.Usage = D3D11_USAGE_STAGING;
            td.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            td.BindFlags = 0;
            gpu.device.CreateTexture2D(&td, None, Some(&mut staging))?;
            Ok(Arc::new(Self {
                gpu: gpu.clone(),
                decoder,
                texture,
                views,
                staging: Mutex::new(staging.ok_or(Error::Invalid("no staging texture"))?),
                busy: AtomicU32::new(0),
                failed: AtomicBool::new(false),
                feedback: AtomicU32::new(1),
                size,
                depth: profile.depth,
                height: td.Height,
            }))
        }
    }

    pub(super) fn picture(self: &Arc<Self>) -> Result<Picture, Error> {
        self.check()?;
        for i in 0..self.views.len() {
            let bit = 1u32 << i;
            if self.busy.fetch_or(bit, Ordering::AcqRel) & bit == 0 {
                return Ok(Picture(Arc::new(Slot {
                    pool: self.clone(),
                    index: i as u8,
                })));
            }
        }
        Err(Error::Invalid("decoder texture array exhausted"))
    }

    fn check(&self) -> Result<(), Error> {
        if self.failed.load(Ordering::Acquire) {
            Err(Error::Invalid("decoder retired"))
        } else {
            Ok(())
        }
    }

    fn poll<T>(&self, mut f: impl FnMut(&Context) -> windows::core::Result<T>) -> Result<T, Error> {
        let rt = &*self.gpu.runtime;
        let result = poll_until(rt, rt.deadline_in(DEVICE_WAIT), || {
            match f(&self.gpu.context.lock()) {
                Err(e)
                    if matches!(e.code().0 as u32, 0x8000000a | 0x8876021c)
                        || e.code() == DXGI_ERROR_WAS_STILL_DRAWING =>
                {
                    None
                }
                other => Some(other),
            }
        });
        match result {
            Some(value) => Ok(value?),
            None => {
                self.failed.store(true, Ordering::Release);
                Err(Error::Invalid("decoder deadline expired"))
            }
        }
    }
}

struct Slot {
    pool: Arc<Pool>,
    index: u8,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.pool
            .busy
            .fetch_and(!(1 << self.index), Ordering::Release);
    }
}

#[derive(Clone)]
pub(super) struct Picture(Arc<Slot>);

/// DXVA_Slice_H264_Short, DXVA_Slice_HEVC_Short and DXVA_Slice_VPx_Short in dxva.h.
#[derive(Immutable, IntoBytes)]
#[repr(C, packed)]
struct Slice {
    start: u32,
    length: u32,
    chopping: u16,
}

fn bitstream<'a>(
    units: impl Iterator<Item = &'a [u8]>,
    annex: bool,
) -> Result<(Vec<u8>, Vec<Slice>), Error> {
    let mut data = Vec::new();
    let mut slices = Vec::new();
    for unit in units {
        if unit.is_empty() {
            return Err(Error::BadData("empty slice"));
        }
        let start = u32::try_from(data.len())?;
        if annex {
            data.extend_from_slice(&[0, 0, 1]);
        }
        data.extend_from_slice(unit);
        slices.push(Slice {
            start,
            length: u32::try_from(data.len())? - start,
            chopping: 0,
        });
    }
    let last = slices.last_mut().ok_or(Error::BadData("no slices"))?;
    data.resize(data.len().next_multiple_of(128), 0);
    last.length = u32::try_from(data.len())? - last.start;
    Ok((data, slices))
}

impl Picture {
    pub(super) fn index(&self) -> u8 {
        self.0.index
    }

    pub(super) fn same_pool(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.pool, &other.0.pool)
    }

    pub(super) fn reference(&self, other: &Self) -> Result<u8, Error> {
        if !self.same_pool(other) {
            return Err(Error::Invalid("reference from another decoder"));
        }
        Ok(other.index())
    }

    pub(super) fn feedback(&self) -> u32 {
        self.0.pool.feedback.fetch_add(1, Ordering::Relaxed).max(1)
    }

    pub(super) fn submit<'a>(
        &self,
        params: &[u8],
        matrix: Option<&[u8]>,
        units: impl Iterator<Item = &'a [u8]>,
        annex: bool,
    ) -> Result<(), Error> {
        let (data, slices) = bitstream(units, annex)?;
        self.submit_buffers(params, matrix, &data, slices.as_bytes())
    }

    pub(super) fn submit_buffers(
        &self,
        params: &[u8],
        matrix: Option<&[u8]>,
        data: &[u8],
        slices: &[u8],
    ) -> Result<(), Error> {
        let pool = &self.0.pool;
        pool.check()?;
        let view = &pool.views[usize::from(self.index())];
        let decoder = &pool.decoder;
        // Keep Begin, Submit and End together even with sessions on different threads.
        let rt = &*pool.gpu.runtime;
        let context = poll_until(rt, rt.deadline_in(DEVICE_WAIT), || {
            let context = pool.gpu.context.lock();
            // SAFETY: the slot owns this decoder's view, on this context's device. Clear input.
            match unsafe { context.decode.DecoderBeginFrame(decoder, view, 0, None) } {
                Ok(()) => Some(Ok(context)),
                Err(e)
                    if matches!(e.code().0 as u32, 0x8000000a | 0x8876021c)
                        || e.code() == DXGI_ERROR_WAS_STILL_DRAWING =>
                {
                    None
                }
                Err(e) => Some(Err(e)),
            }
        })
        .ok_or_else(|| {
            pool.failed.store(true, Ordering::Release);
            Error::Invalid("DecoderBeginFrame timed out")
        })??;
        let video = &context.decode;
        let send = || -> Result<(), Error> {
            let mut buffers = Vec::with_capacity(4);
            let mut put = |kind, bytes| -> Result<(), Error> {
                buffers.push(upload(video, decoder, kind, bytes)?);
                Ok(())
            };
            put(D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, params)?;
            if let Some(m) = matrix {
                put(D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX, m)?;
            }
            put(D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, data)?;
            put(D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, slices)?;
            // SAFETY: all descriptors name buffers filled and released for this frame.
            unsafe {
                video.SubmitDecoderBuffers(decoder, &buffers)?;
            }
            Ok(())
        };
        let result = send();
        // SAFETY: exactly one End for the successful Begin above, including upload failures.
        let end = unsafe { video.DecoderEndFrame(decoder) };
        if result.is_err() || end.is_err() {
            pool.failed.store(true, Ordering::Release);
        }
        if let Err(e) = end {
            if let Err(first) = result {
                log::error!("DXVA: submit before EndFrame failure: {first}");
            }
            return Err(e.into());
        }
        result
    }
}

fn upload(
    video: &ID3D11VideoContext,
    decoder: &ID3D11VideoDecoder,
    kind: D3D11_VIDEO_DECODER_BUFFER_TYPE,
    bytes: &[u8],
) -> Result<D3D11_VIDEO_DECODER_BUFFER_DESC, Error> {
    let mut capacity = 0;
    let mut ptr = std::ptr::null_mut();
    // SAFETY: local out parameters, inside a frame under the exclusive context lock. The driver
    // grants capacity writable bytes apart from the source, released once even on refusal.
    unsafe {
        video.GetDecoderBuffer(decoder, kind, &mut capacity, &mut ptr)?;
        let fits = !ptr.is_null() && bytes.len() <= capacity as usize;
        if fits {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
        }
        video.ReleaseDecoderBuffer(decoder, kind)?;
        if !fits {
            return Err(Error::Buffer {
                kind: kind.0,
                capacity,
                needed: bytes.len(),
            });
        }
    }
    Ok(D3D11_VIDEO_DECODER_BUFFER_DESC {
        BufferType: kind,
        DataSize: bytes.len() as u32,
        ..Default::default()
    })
}

/// The visible rows of a mapped plane, without exposing driver padding.
pub struct Plane<'a> {
    first: *const u8,
    pitch: usize,
    width: usize,
    rows: usize,
    _map: &'a Mapped<'a>,
}

impl Plane<'_> {
    /// First sample, valid for the duration of Frame::read's callback.
    pub fn as_ptr(&self) -> *const u8 {
        self.first
    }

    /// Distance between successive rows.
    pub fn pitch(&self) -> usize {
        self.pitch
    }

    /// Bytes of samples per row.
    pub fn row_bytes(&self) -> usize {
        self.width
    }

    /// Visible row count.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// A single row of samples.
    pub fn row(&self, index: usize) -> Option<&[u8]> {
        if index >= self.rows {
            return None;
        }
        // SAFETY: the mapping is live through the borrow, and the checked crop lies inside it.
        Some(unsafe { std::slice::from_raw_parts(self.first.add(index * self.pitch), self.width) })
    }
}

struct Mapped<'a> {
    pool: &'a Pool,
    texture: &'a ID3D11Texture2D,
}

impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        // SAFETY: constructed only after Map succeeded, with the staging lock still held.
        unsafe {
            self.pool.gpu.context.lock().copy.Unmap(self.texture, 0);
        }
    }
}

/// A decoded picture, holding its array slot until both it and any references are gone.
pub struct Frame {
    picture: Arc<Picture>,
    crop: [u32; 4],
    coded: (u32, u32),
}

impl Frame {
    pub(super) fn new(
        picture: Arc<Picture>,
        (x, y, w, h): (u32, u32, u32, u32),
        coded: (u32, u32),
    ) -> Self {
        Self {
            picture,
            crop: [x, y, w, h],
            coded,
        }
    }

    /// Height of the visible crop.
    pub fn height(&self) -> u32 {
        self.crop[3]
    }

    /// Bits per component, 8 for NV12 or 10 for P010.
    pub fn depth(&self) -> u8 {
        self.picture.0.pool.depth
    }

    /// Restrict landing to an even-origin region of the crop.
    pub fn restrict(&mut self, region: [u32; 4]) -> Result<(), Error> {
        self.crop = crate::core::surfaces::crop_within(self.crop, region)
            .ok_or(Error::BadData("invalid region"))?;
        Ok(())
    }

    /// Read the crop while the staging texture is mapped. For a surface with spare coded rows
    /// the caller may include the rows below the crop.
    pub fn read<T>(
        &self,
        coded_rows: bool,
        read: impl FnOnce(Plane<'_>, Plane<'_>) -> T,
    ) -> Result<T, Error> {
        let pool = &self.picture.0.pool;
        pool.check()?;
        let [x, y, w, h] =
            crate::core::surfaces::crop_within([0, 0, self.coded.0, self.coded.1], self.crop)
                .ok_or(Error::Invalid("crop beyond coded picture"))?;
        if self.coded.0 > pool.size[0] || self.coded.1 > pool.size[1] {
            return Err(Error::Invalid("picture beyond texture"));
        }
        let h = if coded_rows { self.coded.1 - y } else { h };
        let texture = pool.staging.lock();
        // SAFETY: this slot is pinned, both resources have the same shape and format, and no
        // other landing may access the staging texture until Unmap.
        unsafe {
            let ctx = pool.gpu.context.lock();
            ctx.copy.CopySubresourceRegion(
                &*texture,
                0,
                0,
                0,
                0,
                &pool.texture,
                u32::from(self.picture.index()),
                None,
            );
            ctx.copy.Flush();
        }
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: read-only staging allocation with one subresource and a live output struct.
        pool.poll(|ctx| unsafe {
            ctx.copy.Map(
                &*texture,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut map),
            )
        })?;
        let guard = Mapped {
            pool,
            texture: &texture,
        };
        let pitch = map.RowPitch as usize;
        let bytes = if pool.depth == 8 { 1 } else { 2 };
        if map.pData.is_null() || pitch < (x + w.next_multiple_of(2)) as usize * bytes {
            return Err(Error::Invalid("invalid mapped texture or row pitch"));
        }
        let plane = |row: u32, width: u32, rows: u32| Plane {
            first: map
                .pData
                .cast::<u8>()
                .wrapping_add(row as usize * pitch + x as usize * bytes),
            pitch,
            width: width as usize * bytes,
            rows: rows as usize,
            _map: &guard,
        };
        Ok(read(
            plane(y, w, h),
            plane(pool.height + y / 2, w.next_multiple_of(2), h.div_ceil(2)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_offsets_include_start_codes_and_final_padding() {
        assert!(bitstream(std::iter::empty(), true).is_err());
        assert!(bitstream(std::iter::once(&[][..]), true).is_err());
        let (data, slices) = bitstream([&[0x65, 1][..], &[0x41][..]].into_iter(), true).unwrap();
        assert_eq!(data.len(), 128);
        assert_eq!(&data[..9], &[0, 0, 1, 0x65, 1, 0, 0, 1, 0x41]);
        assert!(data[9..].iter().all(|&v| v == 0));
        let pairs: Vec<_> = slices.iter().map(|s| (s.start, s.length)).collect();
        assert_eq!(pairs, [(0, 5), (5, 123)]);
        let (raw, _) = bitstream(std::iter::once(&[42; 128][..]), false).unwrap();
        assert_eq!(raw, [42; 128]);
    }
}
