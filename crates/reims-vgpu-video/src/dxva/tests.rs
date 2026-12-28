use super::*;
use crate::{core::runtime::StdRuntime, known_streams};

#[test]
fn short_slices_only_and_common_limits() {
    let mut cfg = D3D11_VIDEO_DECODER_CONFIG {
        ConfigBitstreamRaw: 2,
        ..Default::default()
    };
    assert!(!PROFILES[0].accepts(&cfg));
    cfg.guidConfigBitstreamEncryption = GUID::from_u128(0x1b81bed0_a0c7_11d3_b984_00c04f2e73c5);
    assert!(PROFILES[0].accepts(&cfg));
    assert!(!PROFILES[1].accepts(&cfg));
    cfg.ConfigBitstreamRaw = 1;
    assert!(PROFILES[1].accepts(&cfg));
    let mut support = Vec::new();
    merge(&mut support, PROFILES[1], [7680, 4320]);
    merge(&mut support, PROFILES[2], [3840, 2160]);
    assert_eq!(support.len(), 1);
    assert!(support[0].ten && support[0].eight);
    assert_eq!(support[0].max, [3840, 2160]);
}

#[test]
fn no_adapter_does_not_open_a_default_device() {
    assert!(Device::open([0xff; 8], StdRuntime::shared()).is_err());
}

#[cfg(not(feature = "windows-vaapi"))]
#[test]
fn va_loader_is_disabled() {
    let result = crate::vaapi::Display::open_adapter(None, StdRuntime::shared());
    assert!(matches!(result, Err(e) if e.to_string().contains("disabled at build time")));
}

fn hardware() -> Result<Arc<Device>, Error> {
    // SAFETY: returned interfaces are owned, and only enumerated adapters are queried.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
        for index in 0.. {
            let info = factory.EnumAdapters1(index)?.GetDesc1()?;
            if info.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let mut id = [0; 8];
            id[..4].copy_from_slice(&info.AdapterLuid.LowPart.to_le_bytes());
            id[4..].copy_from_slice(&info.AdapterLuid.HighPart.to_le_bytes());
            eprintln!(
                "DXGI {}",
                String::from_utf16_lossy(&info.Description).trim_end_matches('\0')
            );
            let gpu = Device::open(id, StdRuntime::shared())?;
            eprintln!("DXVA {:?}", gpu.support());
            return Ok(gpu);
        }
    }
    Err(Error::Invalid("no hardware adapter"))
}

#[test]
#[ignore = "requires D3D11 hardware video decode"]
fn known_pictures() -> Result<(), Error> {
    let gpu = hardware()?;
    for (codec, stream) in [
        (Codec::H264, known_streams::h264(320, 192)),
        (Codec::Hevc, known_streams::hevc(320, 184, 8)),
        (Codec::Hevc, known_streams::hevc(320, 184, 10)),
    ] {
        let bits = stream.bit_depth;
        eprintln!("{codec:?} {bits} bits");
        let mut d = gpu.decoder(codec)?;
        assert!(d.decode(&[]).is_err());
        assert!(
            d.decode(&stream.units[0][..stream.parameter_sets])?
                .is_none()
        );
        for (n, unit) in stream.units.iter().enumerate() {
            let au = if n == 0 {
                &unit[stream.parameter_sets..]
            } else {
                unit
            };
            let mut frame = d.decode(au)?.ok_or(Error::Invalid("missing picture"))?;
            assert_eq!(u32::from(frame.depth()), bits);
            assert!(frame.restrict([1, 0, 16, 16]).is_err());
            frame.read(false, |y, uv| {
                for (i, plane) in [y, uv].iter().enumerate() {
                    assert_eq!(plane.rows(), (stream.height as usize) >> i);
                    assert_eq!(
                        plane.row_bytes(),
                        stream.width as usize * if bits == 8 { 1 } else { 2 }
                    );
                    assert!(plane.row(plane.rows()).is_none());
                    for j in 0..plane.rows() {
                        let row = plane.row(j).unwrap();
                        for x in 0..stream.width as usize {
                            let component = if i == 0 { 0 } else { 1 + x % 2 };
                            let expected =
                                known_streams::sample(component, (x >> i) as u32, j as u32, bits);
                            let actual = if bits == 8 {
                                u16::from(row[x])
                            } else {
                                u16::from_le_bytes([row[2 * x], row[2 * x + 1]]) >> 6
                            };
                            assert_eq!(actual, expected, "picture {n}, plane {i} ({x},{j})");
                        }
                    }
                }
            })?;
        }
        eprintln!("{} pictures matched", stream.units.len());
    }
    Ok(())
}

fn check_hashes(gpu: &Arc<Device>, codec: Codec, file: &[u8], hashes: &str) -> Result<(), Error> {
    let mut d = gpu.decoder(codec)?;
    let samples = vp9::tests::ivf_frames(file);
    let mut actual = Vec::new();
    for sample in samples {
        if let Some(frame) = d.decode(sample)? {
            let hash = frame.read(false, |y, uv| {
                let mut hash = reims_vgpu_video_conformance::md5::Md5::new();
                for plane in [y, uv] {
                    for i in 0..plane.rows() {
                        hash.update(plane.row(i).unwrap());
                    }
                }
                hash.hex()
            })?;
            actual.push(hash);
        }
    }
    assert_eq!(actual.len(), hashes.lines().count());
    for (n, (a, b)) in actual.iter().zip(hashes.lines()).enumerate() {
        assert_eq!(a, b, "frame {n}");
    }
    eprintln!("{} {codec:?} frame hashes matched", actual.len());
    Ok(())
}

#[test]
#[ignore = "requires hardware VP9 profiles 0 and 2"]
fn vp9_hashes() -> Result<(), Error> {
    use vp9::tests::*;
    let gpu = hardware()?;
    for (file, hashes) in [
        (PROFILE_0_IVF, PROFILE_0_MD5),
        (PROFILE_2_IVF, PROFILE_2_MD5),
        (RESIZE_IVF, RESIZE_MD5),
    ] {
        check_hashes(&gpu, Codec::Vp9, file, hashes)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires hardware AV1 Main"]
fn av1_hashes() -> Result<(), Error> {
    let gpu = hardware()?;
    for s in av1::tests::STREAMS
        .iter()
        .filter(|s| s.decodes && s.md5_without_grain.is_none())
    {
        eprintln!("{}", s.name);
        if s.name == "aom-odd" {
            let mut d = gpu.decoder(Codec::Av1)?;
            assert!(matches!(
                d.decode(av1::tests::samples(s.ivf)[0]),
                Err(Error::Unsupported("AV1 below 128x128"))
            ));
        } else if s.name == "aom-superres" {
            let mut d = gpu.decoder(Codec::Av1)?;
            assert!(
                av1::tests::samples(s.ivf)
                    .into_iter()
                    .any(|sample| matches!(
                        d.decode(sample),
                        Err(Error::Unsupported("AV1 super-resolution"))
                    ))
            );
        } else {
            check_hashes(&gpu, Codec::Av1, s.ivf, s.md5)?;
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires hardware AV1 Main"]
fn av1_grain() -> Result<(), Error> {
    let gpu = hardware()?;
    let s = av1::tests::stream("aom-grain");
    check_hashes(&gpu, Codec::Av1, s.ivf, s.md5)
}

#[test]
#[ignore = "requires D3D11 hardware video decode"]
fn malformed_access_units_are_refused_before_submission() -> Result<(), Error> {
    let gpu = hardware()?;
    for (codec, bytes) in [
        (Codec::H264, &[0, 0, 1, 0x65][..]),
        (Codec::Hevc, &[0, 0, 1, 0x26, 1][..]),
        (Codec::Vp9, &[0][..]),
        (Codec::Av1, &[0xff][..]),
    ] {
        let mut decoder = gpu.decoder(codec)?;
        assert!(
            matches!(
                decoder.decode(bytes),
                Err(Error::H264(_) | Error::Hevc(_) | Error::Vp9(_) | Error::Av1(_))
            ),
            "{codec:?}"
        );
    }
    Ok(())
}
