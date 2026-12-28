//! DXVA_PicParams_VP9 (dxva.h). One complete frame per short slice.
use super::*;
use zerocopy::{Immutable, IntoBytes};

#[repr(C, packed)]
#[derive(Immutable, IntoBytes)]
struct Params {
    current: u8,
    profile: u8,
    flags: u16,
    width: u32,
    height: u32,
    depth: [u8; 2],
    filter: u8,
    reserved: u8,
    map: [u8; 8],
    widths: [u32; 8],
    heights: [u32; 8],
    refs: [u8; 3],
    bias: [u8; 4],
    level: u8,
    sharpness: u8,
    control: u8,
    ref_delta: [i8; 4],
    mode_delta: [i8; 2],
    base: i16,
    y: i8,
    dc: i8,
    ac: i8,
    seg: u8,
    tree: [u8; 7],
    pred: [u8; 3],
    features: [[i16; 4]; 8],
    mask: [u8; 8],
    cols: u8,
    rows: u8,
    header: u16,
    partition: u16,
    padding: [u8; 6],
    feedback: u32,
}
const _: () = assert!(size_of::<Params>() == 208);

impl vp9::Accelerator for Accelerator {
    type Picture = Picture;
    type Error = Error;
    fn configure(&mut self, f: &vp9::Format) -> Result<(), Error> {
        if !matches!((f.profile, f.bit_depth), (0, 8) | (2, 10))
            || f.chroma != crate::core::backend::Chroma::Yuv420
        {
            return Err(Error::Unsupported("expected VP9 4:2:0 at 8 or 10 bits"));
        }
        if let Some(pool) = &self.pool
            && pool.depth == f.bit_depth
            && pool.size[0] >= f.room.0
            && pool.size[1] >= f.room.1
        {
            return Ok(());
        }
        self.configure_pool(Codec::Vp9, f.bit_depth, [f.room.0, f.room.1], 8)
    }
    fn new_picture(&mut self) -> Result<Picture, Error> {
        self.picture()
    }
    fn decode_frame(
        &mut self,
        picture: &Picture,
        p: &vp9::FrameParams<'_, Picture>,
    ) -> Result<(), Error> {
        let h = p.header;
        let mut map = [0xff; 8];
        let mut widths = [0; 8];
        let mut heights = [0; 8];
        let mut refs = [0xff; 3];
        if !h.is_intra() {
            for (i, r) in p.references.iter().enumerate() {
                if let Some(r) = r
                    && picture.same_pool(r.picture)
                {
                    map[i] = picture.reference(r.picture)?;
                    widths[i] = r.width;
                    heights[i] = r.height;
                }
            }
            for (to, &index) in refs.iter_mut().zip(&h.ref_frame_idx) {
                *to = map[usize::from(index)];
                if *to == 0xff {
                    return Err(vp9::Error::MissingReference.into());
                }
            }
        }
        let (l, q, s) = (&h.loop_filter, &h.quantization, &h.segmentation);
        let [a, b, c] = h.ref_frame_sign_bias.map(u8::from);
        let use_previous = !h.is_intra()
            && !h.error_resilient_mode
            && self.previous.take() == Some((h.width, h.height));
        let params = Params {
            current: picture.index(),
            profile: h.profile,
            flags: u16::from(!h.key_frame)
                | (u16::from(h.show_frame) << 1)
                | (u16::from(h.error_resilient_mode) << 2)
                | (1 << 3)
                | (1 << 4)
                | (u16::from(h.refresh_frame_context) << 6)
                | (u16::from(h.frame_parallel_decoding_mode) << 7)
                | (u16::from(h.intra_only) << 8)
                | (u16::from(h.frame_context_idx) << 9)
                | (u16::from(h.reset_frame_context) << 11)
                | (u16::from(h.allow_high_precision_mv) << 13),
            width: h.width,
            height: h.height,
            depth: [h.color.bit_depth - 8; 2],
            filter: h.interp_filter,
            reserved: 0,
            map,
            widths,
            heights,
            refs,
            bias: [0, a, b, c],
            level: l.level,
            sharpness: l.sharpness,
            control: u8::from(l.delta_enabled)
                | (u8::from(l.delta_update) << 1)
                | (u8::from(use_previous) << 2),
            ref_delta: l.ref_deltas,
            mode_delta: l.mode_deltas,
            base: i16::from(q.base_q_idx),
            y: q.delta_q_y_dc,
            dc: q.delta_q_uv_dc,
            ac: q.delta_q_uv_ac,
            seg: u8::from(s.enabled)
                | (u8::from(s.update_map) << 1)
                | (u8::from(s.temporal_update) << 2)
                | (u8::from(s.abs_or_delta_update) << 3),
            tree: s.tree_probs,
            pred: s.pred_probs,
            features: s.feature_data,
            mask: s.feature_enabled.map(|row| {
                row.into_iter()
                    .enumerate()
                    .fold(0, |bits, (i, on)| bits | (u8::from(on) << i))
            }),
            cols: h.tile_cols_log2,
            rows: h.tile_rows_log2,
            header: h.uncompressed_header_size.into(),
            partition: h.header_size_in_bytes,
            padding: [0; 6],
            feedback: picture.feedback(),
        };
        picture.submit(params.as_bytes(), None, std::iter::once(p.frame), false)?;
        self.previous = h.show_frame.then_some((h.width, h.height));
        Ok(())
    }
}
