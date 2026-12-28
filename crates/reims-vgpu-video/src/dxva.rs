//! Stateless D3D11 Video decoders on the Vulkan adapter. The codec modules own the DPB and
//! parse the headers. DXVA gets short slices and an index into one texture array per sequence.
//! A picture pins its slot through both prediction and landing. Only the immediate context
//! needs serialization. It never sees guest memory.

use crate::codec::{PictureStart, av1, h264, hevc, vp9};
use crate::core::{runtime::Runtime, sync::Mutex};
use std::sync::Arc;
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory4,
};
use windows::core::{GUID, Interface};

mod aom;
mod avc;
mod h265;
mod surface;
#[cfg(test)]
mod tests;
mod vp;
pub use surface::{Frame, Plane};
use surface::{Picture, Pool};

/// Pictures a session can keep beside its DPB and current picture.
pub const SPARES: usize = 3;

/// Why the decoder or a picture was refused.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A D3D11 or DXGI call failed.
    #[error("D3D11 Video: {0}")]
    Driver(#[from] windows::core::Error),
    /// A stream feature the adapter or this backend cannot decode.
    #[error("DXVA unsupported: {0}")]
    Unsupported(&'static str),
    /// Malformed input or an invalid output region.
    #[error("DXVA bad data: {0}")]
    BadData(&'static str),
    /// A driver limit or invalid frame.
    #[error("DXVA: {0}")]
    Invalid(&'static str),
    /// A driver buffer smaller than the picture.
    #[error("DXVA buffer {kind} has {capacity} bytes, needs {needed}")]
    Buffer {
        /// D3D11 buffer type.
        kind: i32,
        /// Bytes the driver supplied.
        capacity: u32,
        /// Bytes the picture needs.
        needed: usize,
    },
    /// H.264 syntax or reference error.
    #[error("H.264: {0}")]
    H264(#[from] h264::Error),
    /// HEVC syntax or reference error.
    #[error("HEVC: {0}")]
    Hevc(#[from] hevc::Error),
    /// AV1 syntax or reference error.
    #[error("AV1: {0}")]
    Av1(#[from] av1::Error),
    /// VP9 syntax or reference error.
    #[error("VP9: {0}")]
    Vp9(#[from] vp9::Error),
    /// A field outside DXVA's representation.
    #[error("DXVA integer overflow: {0}")]
    Overflow(#[from] std::num::TryFromIntError),
}

impl Error {
    /// Whether the stream can continue after skipping this picture.
    pub fn is_picture_error(&self) -> bool {
        match self {
            Self::H264(e) => e.is_picture_error(),
            Self::Hevc(e) => e.is_picture_error(),
            Self::Av1(e) => e.is_picture_error(),
            Self::Vp9(e) => e.is_picture_error(),
            _ => false,
        }
    }
}

/// A codec exposed to the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Baseline, Main and High.
    H264,
    /// Main and Main 10.
    Hevc,
    /// Main, for paravirtual sessions.
    Av1,
    /// Profiles 0 and 2.
    Vp9,
}

#[derive(Clone, Copy)]
struct Profile {
    codec: Codec,
    depth: u8,
    guid: GUID,
}

const PROFILES: [Profile; 7] = [
    Profile {
        codec: Codec::H264,
        depth: 8,
        guid: D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
    },
    Profile {
        codec: Codec::Hevc,
        depth: 8,
        guid: D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
    },
    Profile {
        codec: Codec::Hevc,
        depth: 10,
        guid: D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10,
    },
    Profile {
        codec: Codec::Av1,
        depth: 8,
        guid: D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
    },
    Profile {
        codec: Codec::Av1,
        depth: 10,
        guid: D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
    },
    Profile {
        codec: Codec::Vp9,
        depth: 8,
        guid: D3D11_DECODER_PROFILE_VP9_VLD_PROFILE0,
    },
    Profile {
        codec: Codec::Vp9,
        depth: 10,
        guid: D3D11_DECODER_PROFILE_VP9_VLD_10BIT_PROFILE2,
    },
];

impl Profile {
    fn desc(self, [width, height]: [u32; 2]) -> D3D11_VIDEO_DECODER_DESC {
        D3D11_VIDEO_DECODER_DESC {
            Guid: self.guid,
            SampleWidth: width,
            SampleHeight: height,
            OutputFormat: if self.depth == 8 {
                DXGI_FORMAT_NV12
            } else {
                DXGI_FORMAT_P010
            },
        }
    }

    fn accepts(self, config: &D3D11_VIDEO_DECODER_CONFIG) -> bool {
        const CLEAR: GUID = GUID::from_u128(0x1b81bed0_a0c7_11d3_b984_00c04f2e73c5);
        config.guidConfigBitstreamEncryption == CLEAR
            && config.ConfigBitstreamRaw == if self.codec == Codec::H264 { 2 } else { 1 }
    }
}

/// Decoder limits shared by the advertised depths of one codec.
#[derive(Debug, Clone, Copy)]
pub struct Support {
    /// The stream codec.
    pub codec: Codec,
    /// NV12 output available.
    pub eight: bool,
    /// P010 output available.
    pub ten: bool,
    /// Largest common size probed.
    pub max: [u32; 2],
}

struct Context {
    copy: ID3D11DeviceContext,
    decode: ID3D11VideoContext,
}

/// One hardware adapter, identified by its DXGI LUID.
pub struct Device {
    device: ID3D11Device,
    video: ID3D11VideoDevice,
    context: Mutex<Context>,
    runtime: Arc<dyn Runtime>,
    support: Vec<Support>,
}

impl Device {
    /// Open exactly this adapter. Software adapters and WARP are never candidates.
    pub fn open(luid: [u8; 8], runtime: Arc<dyn Runtime>) -> Result<Arc<Self>, Error> {
        let [a, b, c, d, e, f, g, h] = luid;
        let id = LUID {
            LowPart: u32::from_le_bytes([a, b, c, d]),
            HighPart: i32::from_le_bytes([e, f, g, h]),
        };
        let (mut device, mut copy) = (None, None);
        // SAFETY: the factory and adapter are owned COM references. The outputs are local
        // Options, and UNKNOWN selects the supplied adapter. D3D11 is multithreaded by default.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
            let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(id)?;
            if adapter.GetDesc1()?.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                return Err(Error::Invalid("software adapter"));
            }
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut copy),
            )?;
        }
        let device = device.ok_or(Error::Invalid("no device"))?;
        let copy = copy.ok_or(Error::Invalid("no immediate context"))?;
        let mut gpu = Self {
            video: device.cast()?,
            device,
            context: Mutex::new(Context {
                decode: copy.cast()?,
                copy,
            }),
            runtime,
            support: Vec::new(),
        };
        for profile in PROFILES {
            match gpu.probe(profile) {
                Ok(max) => merge(&mut gpu.support, profile, max),
                Err(why) => log::info!(
                    "DXVA: {:?} {} bit unavailable: {why}",
                    profile.codec,
                    profile.depth
                ),
            }
        }
        if gpu.support.is_empty() {
            return Err(Error::Invalid("no clear short-slice decoder"));
        }
        Ok(Arc::new(gpu))
    }

    /// Only profiles with a matching driver configuration.
    pub fn support(&self) -> &[Support] {
        &self.support
    }

    fn probe(&self, profile: Profile) -> Result<[u32; 2], Error> {
        // SAFETY: all queried indices are in this device's own enumeration.
        unsafe {
            let mut found = false;
            for i in 0..self.video.GetVideoDecoderProfileCount() {
                if self.video.GetVideoDecoderProfile(i)? == profile.guid {
                    found = true;
                    break;
                }
            }
            if !found
                || !self
                    .video
                    .CheckVideoDecoderFormat(&profile.guid, profile.desc([0; 2]).OutputFormat)?
                    .as_bool()
            {
                return Err(Error::Invalid("profile or output format unavailable"));
            }
        }
        for size in [
            [7680, 4320],
            [4096, 2160],
            [3840, 2160],
            [1920, 1088],
            [1280, 720],
            [640, 480],
        ] {
            if profile.codec == Codec::H264 && size[0] > 4096 {
                continue;
            }
            match self.config(profile, size) {
                Ok(_) => return Ok(size),
                Err(e) => log::debug!("DXVA: {:?} at {size:?}: {e}", profile.codec),
            }
        }
        Err(Error::Invalid("no supported picture size"))
    }

    fn config(
        &self,
        profile: Profile,
        size: [u32; 2],
    ) -> Result<D3D11_VIDEO_DECODER_CONFIG, Error> {
        let desc = profile.desc(size);
        // SAFETY: the configuration index belongs to this exact descriptor and the driver
        // writes only the local configuration.
        unsafe {
            for i in 0..self.video.GetVideoDecoderConfigCount(&desc)? {
                let mut config = D3D11_VIDEO_DECODER_CONFIG::default();
                self.video.GetVideoDecoderConfig(&desc, i, &mut config)?;
                if profile.accepts(&config) {
                    return Ok(config);
                }
            }
        }
        Err(Error::Invalid(
            "no clear short-slice configuration for size",
        ))
    }

    /// Start an independent stream in decode order.
    pub fn decoder(self: &Arc<Self>, codec: Codec) -> Result<Decoder, Error> {
        let caps = self
            .support
            .iter()
            .find(|s| s.codec == codec)
            .ok_or(Error::Unsupported("unsupported codec"))?;
        let accel = Accelerator {
            gpu: self.clone(),
            pool: None,
            previous: None,
        };
        let inner = match codec {
            Codec::H264 => {
                let mut d = h264::Decoder::new(accel, h264::NalFormat::AnnexB);
                d.set_output_order(h264::OutputOrder::Decode);
                Stream::H264(Box::new(d))
            }
            Codec::Hevc => {
                let mut d = hevc::Decoder::new(accel, hevc::NalFormat::AnnexB);
                d.set_output_order(hevc::OutputOrder::Decode);
                Stream::Hevc(Box::new(d))
            }
            Codec::Av1 => Stream::Av1(Box::new(av1::Decoder::new(
                accel,
                av1::Limits::up_to(caps.max[0], caps.max[1]),
            ))),
            Codec::Vp9 => Stream::Vp9(Box::new(vp9::Decoder::new(accel))),
        };
        Ok(Decoder(inner))
    }
}

fn merge(support: &mut Vec<Support>, p: Profile, max: [u32; 2]) {
    if let Some(s) = support.iter_mut().find(|s| s.codec == p.codec) {
        s.eight |= p.depth == 8;
        s.ten |= p.depth == 10;
        s.max = [max[0].min(s.max[0]), max[1].min(s.max[1])];
    } else {
        support.push(Support {
            codec: p.codec,
            eight: p.depth == 8,
            ten: p.depth == 10,
            max,
        });
    }
}

struct Accelerator {
    gpu: Arc<Device>,
    pool: Option<Arc<Pool>>,
    previous: Option<(u32, u32)>,
}

impl Accelerator {
    fn configure_pool(
        &mut self,
        codec: Codec,
        depth: u8,
        size: [u32; 2],
        refs: usize,
    ) -> Result<(), Error> {
        let profile = PROFILES
            .into_iter()
            .find(|p| p.codec == codec && p.depth == depth)
            .ok_or(Error::Unsupported("unsupported depth"))?;
        self.pool = None;
        self.previous = None;
        self.pool = Some(Pool::new(&self.gpu, profile, size, refs)?);
        Ok(())
    }

    fn picture(&self) -> Result<Picture, Error> {
        self.pool
            .as_ref()
            .ok_or(Error::Invalid("decoder not configured"))?
            .picture()
    }
}

enum Stream {
    H264(Box<h264::Decoder<Accelerator>>),
    Hevc(Box<hevc::Decoder<Accelerator>>),
    Av1(Box<av1::Decoder<Accelerator>>),
    Vp9(Box<vp9::Decoder<Accelerator>>),
}

/// A session of one codec. Bitstream bytes are copied before the call returns.
pub struct Decoder(Stream);

impl Decoder {
    /// Parameter sets or one Annex B access unit, one VP9 sample or an AV1 temporal unit.
    pub fn decode(&mut self, bytes: &[u8]) -> Result<Option<Frame>, Error> {
        if bytes.is_empty() {
            return Err(Error::BadData("empty access unit"));
        }
        let mut frames: Vec<_> = match &mut self.0 {
            Stream::H264(d) => d
                .decode(bytes, 0)?
                .into_iter()
                .map(|o| Frame::new(o.picture, o.crop, o.coded_size))
                .collect(),
            Stream::Hevc(d) => d
                .decode(bytes, 0)?
                .into_iter()
                .map(|o| Frame::new(o.picture, o.crop, o.coded_size))
                .collect(),
            Stream::Av1(d) => d
                .decode(bytes, 0)?
                .into_iter()
                .map(|o| Frame::new(o.picture, (0, 0, o.size.0, o.size.1), o.size))
                .collect(),
            Stream::Vp9(d) => d
                .decode(bytes, 0)?
                .into_iter()
                .map(|o| Frame::new(o.picture, (0, 0, o.size.0, o.size.1), o.size))
                .collect(),
        };
        if frames.len() > 1 {
            return Err(Error::BadData("multiple pictures for one output"));
        }
        Ok(frames.pop())
    }

    /// Give VP9 enough room for a stream that changes resolution between references.
    pub fn make_room_for(&mut self, size: (u32, u32)) {
        if let Stream::Vp9(d) = &mut self.0 {
            d.make_room_for(size);
        }
    }

    /// First slice of the last access unit.
    pub fn last_picture(&self) -> Option<PictureStart> {
        match &self.0 {
            Stream::H264(d) => d.last_picture(),
            Stream::Hevc(d) => d.last_picture(),
            Stream::Vp9(_) | Stream::Av1(_) => None,
        }
    }
}
