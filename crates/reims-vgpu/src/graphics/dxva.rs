//! Windows hardware video on the Vulkan device's DXGI adapter. DXVA owns its reference
//! surfaces. The existing landing queue copies NV12 or P010 rows into guest pages or staging.

use super::av1::{GuestAv1, HOST_VIDEO_CODEC_AV1};
use super::decode::{GraphicsVideo, GraphicsVideoSession, GuestDecoder, GuestOutput, LaterCodec};
use super::media_foundation::Encoders;
use super::video_host::{
    BackendError, DecodeOutput, HostDecoder, HostPicture, HostVideoSession, Landing, PassedPicture,
    SourcePlane, h264_entry, hevc_entry, once_a_device, picture_error, vp9_entry,
};
use reims_vgpu_graphics::wire::{
    RGFX_VIDEO_CODEC_H264, RGFX_VIDEO_CODEC_HEVC, RGFX_VIDEO_CODEC_VP9, RGFX_VIDEO_DECODE,
    RGFX_VIDEO_ENCODE, RgfxVideoCodecCaps, RgfxVideoEncodeCaps,
};
use reims_vgpu_video::codec::{PictureStart, av1, h264, hevc, vp9};
use reims_vgpu_video::core::backend::{BackendError as VideoError, Chroma, PixelFormat};
use reims_vgpu_video::core::device_memory::GuestTarget;
use reims_vgpu_video::core::runtime::Runtime;
use reims_vgpu_video::dxva::{Codec, Decoder, Device, Error, Frame, Plane, SPARES, Support};
use reims_vgpu_video::paravirt::{Decoded, LandedBy, Stream};
use reims_vgpu_vulkan::RtPlatform;
use reims_vgpu_vulkan::core::platform::{Handle as _, Platform};
use std::sync::Arc;

type RtDevice = <RtPlatform as Platform>::Device;
const NAME: &str = "D3D11 Video";

pub(super) fn open(
    device: &RtDevice,
    runtime: Arc<dyn Runtime>,
) -> Option<Arc<dyn GraphicsVideo<RtPlatform>>> {
    let video = once_a_device(device.facts().registry_id, || {
        let Some(luid) = device.host_gpu().luid else {
            log::info!("hardware video: no {NAME}: Vulkan device has no LUID");
            return None;
        };
        let gpu = Device::open(luid, runtime.clone())
            .inspect_err(|e| log::info!("hardware video: no {NAME}: {e}"))
            .ok()?;
        log::info!("hardware video: {NAME}: {:?}", gpu.support());
        let encoders = Encoders::open(luid, &runtime);
        encoders.begin();
        Some(Video {
            device: device.clone_ref(),
            runtime,
            gpu,
            encoders,
        })
    })?;
    Some(video)
}

struct Video {
    device: RtDevice,
    runtime: Arc<dyn Runtime>,
    gpu: Arc<Device>,
    encoders: Encoders,
}

fn number(codec: Codec) -> u32 {
    match codec {
        Codec::H264 => RGFX_VIDEO_CODEC_H264,
        Codec::Hevc => RGFX_VIDEO_CODEC_HEVC,
        Codec::Vp9 => RGFX_VIDEO_CODEC_VP9,
        Codec::Av1 => HOST_VIDEO_CODEC_AV1,
    }
}

fn entry(s: &Support) -> Option<RgfxVideoCodecCaps> {
    let caps = RgfxVideoCodecCaps {
        codec: number(s.codec),
        direction: RGFX_VIDEO_DECODE,
        min_size: [128; 2],
        max_size: s.max,
        bitstream_alignment: 1,
        ..Default::default()
    };
    Some(match s.codec {
        Codec::H264 => h264_entry(caps, true, true),
        Codec::Hevc => hevc_entry(caps, s.eight, s.ten),
        Codec::Vp9 => vp9_entry(caps, s.eight, s.ten),
        Codec::Av1 => return None,
    })
}

impl Video {
    fn support(&self, id: u32) -> Option<&Support> {
        self.gpu.support().iter().find(|s| number(s.codec) == id)
    }
    fn decoder(&self, id: u32) -> Option<Decoder> {
        self.gpu
            .decoder(self.support(id)?.codec)
            .inspect_err(|e| log::warn!("{NAME}: {e}"))
            .ok()
    }
}

impl GraphicsVideo<RtPlatform> for Video {
    fn caps(&self) -> Vec<RgfxVideoCodecCaps> {
        self.gpu
            .support()
            .iter()
            .filter_map(entry)
            .chain(self.encoders.entry().map(|e| e.0))
            .collect()
    }
    fn encode_caps(&self, codec: &RgfxVideoCodecCaps) -> RgfxVideoEncodeCaps {
        self.encoders
            .entry()
            .filter(|e| e.0 == *codec)
            .map(|e| e.1)
            .unwrap_or_default()
    }
    fn on_later_codec(&self, found: LaterCodec) -> bool {
        self.encoders.on_found(found)
    }

    fn session(
        &self,
        codec: u32,
        direction: u32,
    ) -> Option<Arc<dyn GraphicsVideoSession<RtPlatform>>> {
        match (codec, direction) {
            (RGFX_VIDEO_CODEC_H264, RGFX_VIDEO_ENCODE) => {
                self.encoders.session::<RtPlatform>(&self.device)
            }
            (RGFX_VIDEO_CODEC_H264 | RGFX_VIDEO_CODEC_HEVC, RGFX_VIDEO_DECODE) => {
                let decoder = self.decoder(codec)?;
                Some(Arc::new(HostVideoSession::<RtPlatform>::new(
                    &self.device,
                    self.runtime.clone(),
                    codec,
                    NAME,
                    Box::new(decoder),
                )?))
            }
            _ => None,
        }
    }

    fn guest_decodes(&self) -> bool {
        true
    }
    fn guest_av1(&self) -> Option<GuestAv1> {
        let s = self.support(HOST_VIDEO_CODEC_AV1)?;
        s.eight.then_some(GuestAv1 {
            max_width: s.max[0],
            max_height: s.max[1],
            ten_bit: s.ten,
            min_width: 128,
            min_height: 128,
        })
    }
    fn guest_declines(&self, codec: u32, stream: &Stream) -> Option<String> {
        let Some(s) = self.support(codec) else {
            return Some(format!("{NAME}: unsupported codec {codec}"));
        };
        let depth = match stream.luma_bits {
            8 => s.eight,
            10 => s.ten,
            _ => false,
        };
        if !depth
            || stream.chroma_bits != stream.luma_bits
            || stream.chroma_format_idc != 1
            || stream.range_extensions
        {
            return Some(format!(
                "{NAME}: unsupported depth or chroma format for {:?}",
                s.codec
            ));
        }
        super::decode_sizes::DecodeSizes {
            min: (128, 128),
            max: (s.max[0], s.max[1]),
            max_macroblocks: None,
        }
        .declines(NAME, stream.width, stream.height)
    }
    fn guest_decoder(&self, codec: u32) -> Option<Box<dyn GuestDecoder<RtPlatform>>> {
        Some(Box::new(self.decoder(codec)?))
    }
}

fn session_error(e: Error) -> BackendError {
    if e.is_picture_error() {
        picture_error(e)
    } else {
        Box::new(e)
    }
}

impl HostDecoder<RtPlatform> for Decoder {
    fn parameter_sets(&mut self, sets: &[u8]) -> Result<(), BackendError> {
        if !sets.is_empty() && self.decode(sets)?.is_some() {
            return Err("picture in parameter sets".into());
        }
        Ok(())
    }

    fn decode(
        &mut self,
        au: &[u8],
        output: &DecodeOutput<RtPlatform>,
    ) -> Result<Option<Box<dyn HostPicture<RtPlatform>>>, BackendError> {
        let Some(frame) = self.decode(au).map_err(session_error)? else {
            return Ok(None);
        };
        let bytes = if frame.depth() == 8 { 1 } else { 2 };
        if output.luma.width.checked_mul(bytes) != Some(output.luma.row_bytes)
            || output.chroma.width.checked_mul(2 * bytes) != Some(output.chroma.row_bytes)
        {
            return Err("DXVA picture depth does not match output".into());
        }
        Ok(Some(Box::new(frame)))
    }
    fn passes(&self) -> bool {
        true
    }
    fn pass(&mut self, au: &[u8]) -> Result<Option<Box<dyn PassedPicture>>, BackendError> {
        Ok(self
            .decode(au)
            .map_err(session_error)?
            .map(|f| Box::new(f) as Box<dyn PassedPicture>))
    }
    fn most_unlanded(&self) -> usize {
        SPARES
    }
    fn last_picture(&self) -> Option<PictureStart> {
        Decoder::last_picture(self)
    }
}

impl PassedPicture for Frame {
    fn wait(self: Box<Self>) -> Result<(), BackendError> {
        self.read(false, |_, _| ())?;
        Ok(())
    }
}

impl HostPicture<RtPlatform> for Frame {
    fn land(self: Box<Self>, to: &mut Landing<'_, RtPlatform>) -> Result<(), BackendError> {
        let coded =
            to.luma.height <= u64::from(self.height()) && to.luma.rows_held > to.luma.height;
        self.read(coded, |y, uv| {
            let source = |p: &Plane<'_>| SourcePlane {
                at: p.as_ptr(),
                bytes_per_row: p.pitch(),
                row_bytes: p.row_bytes(),
                rows: p.rows(),
            };
            // SAFETY: read holds the checked staging mapping for the whole copy. This private
            // D3D11 allocation cannot alias guest pages or the platform's staging buffers.
            unsafe { to.copy_rows(source(&y), source(&uv)) }
        })?
    }
}

fn guest_error(e: Error) -> VideoError {
    let why = e.to_string();
    match e {
        Error::H264(h264::Error::MissingReference)
        | Error::Hevc(hevc::Error::MissingReference | hevc::Error::Unrecovered)
        | Error::Vp9(vp9::Error::MissingReference)
        | Error::Av1(av1::Error::MissingReference) => VideoError::MissingReference(why),
        Error::Hevc(hevc::Error::SkippedLeadingPicture) => VideoError::SkippedLeadingPicture(why),
        Error::H264(h264::Error::Unsupported(_))
        | Error::Hevc(hevc::Error::Unsupported(_))
        | Error::Vp9(vp9::Error::Unsupported(_))
        | Error::Av1(av1::Error::Unsupported(_))
        | Error::Unsupported(_)
        | Error::Buffer { .. } => VideoError::Unsupported(why),
        Error::BadData(_) | Error::H264(_) | Error::Hevc(_) | Error::Vp9(_) | Error::Av1(_) => {
            VideoError::BadData(why)
        }
        _ => VideoError::Malfunction(why),
    }
}

impl GuestDecoder<RtPlatform> for Decoder {
    fn decode(
        &mut self,
        sets: &[u8],
        au: &[u8],
        output: &GuestOutput<'_, RtPlatform>,
        region: Option<[u32; 4]>,
    ) -> Result<Decoded, VideoError> {
        if !sets.is_empty() && self.decode(sets).map_err(guest_error)?.is_some() {
            return Err(VideoError::BadData("picture in parameter sets".into()));
        }
        self.make_room_for((output.layout.width, output.layout.height));
        let Some(mut frame) = self.decode(au).map_err(guest_error)? else {
            return Ok(Decoded::Skipped);
        };
        if let Some(r) = region {
            frame.restrict(r).map_err(guest_error)?;
        }
        let format = output.layout.pixel_format;
        if !PixelFormat::from_fourcc(format)
            .is_some_and(|f| f.chroma() == Chroma::Yuv420 && f.bit_depth() == frame.depth())
        {
            return Err(VideoError::Unsupported(format!(
                "{NAME}: output format {format}"
            )));
        }
        let planes = GuestTarget::of_copies(&output.layout, output.memory)
            .map_err(VideoError::Unsupported)?
            .planes();
        let view = super::vt::surface_view(output.memory)?;
        frame
            .read(false, |y, uv| {
                // SAFETY: surface_view verified the entire mapped length. The guest lends these
                // pages exclusively until decode returns and view holds them mapped throughout.
                let surface = unsafe {
                    std::slice::from_raw_parts_mut(
                        view.first.as_ptr().add(view.offset),
                        output.memory.length(),
                    )
                };
                for (dest, src) in planes.into_iter().zip([y, uv]) {
                    for i in 0..dest.rows as usize {
                        let start = dest.offset + i * dest.bytes_per_row;
                        let row = &mut surface[start..start + dest.row_bytes];
                        let from = src.row(i).unwrap_or_default();
                        let count = row.len().min(from.len());
                        row[..count].copy_from_slice(&from[..count]);
                        row[count..].fill(0);
                    }
                }
            })
            .map_err(guest_error)?;
        Ok(Decoded::Landed(LandedBy::Cpu))
    }
    fn decodes_regions(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reims_vgpu_graphics::wire::{RGFX_VIDEO_FORMAT_P010, RGFX_VIDEO_HEVC_MAIN_10};

    #[test]
    fn only_enumerated_profiles_are_offered_and_av1_stays_paravirtual() {
        let mut caps = Support {
            codec: Codec::Hevc,
            eight: false,
            ten: true,
            max: [3840, 2160],
        };
        let item = entry(&caps).unwrap();
        assert_eq!(item.profiles, RGFX_VIDEO_HEVC_MAIN_10);
        assert_eq!(item.formats, RGFX_VIDEO_FORMAT_P010);
        assert_eq!(item.max_size, caps.max);
        caps.codec = Codec::Av1;
        assert!(entry(&caps).is_none());
    }

    #[test]
    fn stream_and_device_failures_have_distinct_guest_statuses() {
        assert!(matches!(
            guest_error(Error::Hevc(hevc::Error::MissingReference)),
            VideoError::MissingReference(_)
        ));
        assert!(matches!(
            guest_error(Error::Vp9(vp9::Error::Truncated)),
            VideoError::BadData(_)
        ));
        assert!(matches!(
            guest_error(Error::Av1(av1::Error::Unsupported("profile"))),
            VideoError::Unsupported(_)
        ));
        assert!(matches!(
            guest_error(Error::Unsupported("AV1 super-resolution")),
            VideoError::Unsupported(_)
        ));
        assert!(matches!(
            guest_error(Error::BadData("empty access unit")),
            VideoError::BadData(_)
        ));
        assert!(matches!(
            guest_error(Error::Invalid("decoder retired")),
            VideoError::Malfunction(_)
        ));
    }
}
