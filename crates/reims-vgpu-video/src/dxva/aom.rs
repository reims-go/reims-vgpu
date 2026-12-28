//! DXVA_PicParams_AV1 and DXVA_Tile_AV1. The seven predictions name slots. Only
//! the eight-entry slot map names array slices.
//!
//! The RTX 4070 Ti with driver 621.47 accepts aom-superres but produces incorrect
//! inter pictures. Decline super-resolution until those frames match the reference.
use super::*;
use av1::{
    frame::{FilmGrainParams, FrameHeader},
    sequence::SequenceHeader,
    tile_group::TileGroup,
};
use zerocopy::{Immutable, IntoBytes};

#[repr(C, packed)]
#[derive(Immutable, IntoBytes, Clone, Copy, Default)]
struct Reference {
    width: u32,
    height: u32,
    transform: [i32; 6],
    motion: u8,
    index: u8,
    reserved: u16,
}

#[repr(C, packed)]
#[derive(Immutable, IntoBytes)]
struct Params {
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
    current: u8,
    denom: u8,
    depth: u8,
    profile: u8,
    cols: u8,
    rows: u8,
    context: u16,
    widths: [u16; 64],
    heights: [u16; 64],
    tools: u32,
    format: u8,
    primary: u8,
    order: u8,
    order_bits: u8,
    refs: [Reference; 7],
    map: [u8; 8],
    level: [u8; 4],
    sharp: u8,
    filter: u8,
    ref_delta: [i8; 8],
    mode_delta: [i8; 2],
    delta_res: u8,
    restoration: [u8; 3],
    log_size: [u16; 3],
    reserved: u16,
    quant: u8,
    base: u8,
    deltas: [i8; 5],
    matrix: [u8; 3],
    unused: u16,
    cdef: u8,
    y: [u8; 8],
    uv: [u8; 8],
    interp: u8,
    seg: u8,
    padding: [u8; 3],
    mask: [u8; 8],
    data: [[i16; 8]; 8],
    grain: Grain,
    reserved32: u32,
    feedback: u32,
}
const _: () = assert!(size_of::<Params>() == 912);

#[repr(C, packed)]
#[derive(Immutable, IntoBytes, Default)]
struct Grain {
    flags: u16,
    seed: u16,
    y: [[u8; 2]; 14],
    ny: u8,
    cb: [[u8; 2]; 10],
    nb: u8,
    cr: [[u8; 2]; 10],
    nr: u8,
    ar_y: [u8; 24],
    ar_cb: [u8; 25],
    ar_cr: [u8; 25],
    mult: [u8; 4],
    reserved: u8,
    cb_offset: u16,
    cr_offset: u16,
}

impl Grain {
    fn from_header(g: &FilmGrainParams, identity: bool) -> Self {
        if !g.apply_grain {
            return Self::default();
        }
        let bias = |x: i8| x.cast_unsigned().wrapping_add(128);
        Self {
            flags: 1
                | (u16::from(g.grain_scaling_minus_8) << 1)
                | (u16::from(g.chroma_scaling_from_luma) << 3)
                | (u16::from(g.ar_coeff_lag) << 4)
                | (u16::from(g.ar_coeff_shift_minus_6) << 6)
                | (u16::from(g.grain_scale_shift) << 8)
                | (u16::from(g.overlap_flag) << 10)
                | (u16::from(g.clip_to_restricted_range) << 11)
                | (u16::from(identity) << 12),
            seed: g.grain_seed,
            y: std::array::from_fn(|i| [g.point_y_value[i], g.point_y_scaling[i]]),
            ny: g.num_y_points,
            cb: std::array::from_fn(|i| [g.point_cb_value[i], g.point_cb_scaling[i]]),
            nb: g.num_cb_points,
            cr: std::array::from_fn(|i| [g.point_cr_value[i], g.point_cr_scaling[i]]),
            nr: g.num_cr_points,
            ar_y: g.ar_coeffs_y.map(bias),
            ar_cb: g.ar_coeffs_cb.map(bias),
            ar_cr: g.ar_coeffs_cr.map(bias),
            mult: [g.cb_mult, g.cb_luma_mult, g.cr_mult, g.cr_luma_mult],
            reserved: 0,
            cb_offset: g.cb_offset,
            cr_offset: g.cr_offset,
        }
    }
}

#[repr(C, packed)]
#[derive(Immutable, IntoBytes)]
struct Tile {
    offset: u32,
    size: u32,
    row: u16,
    column: u16,
    reserved: u16,
    anchor: u8,
    padding: u8,
}

fn dimensions(dims: &[u32]) -> Result<[u16; 64], Error> {
    if dims.len() > 64 {
        return Err(Error::Unsupported("AV1 tile grid exceeds 64"));
    }
    let mut out = [0; 64];
    for (to, &n) in out.iter_mut().zip(dims) {
        *to = n.try_into()?;
    }
    Ok(out)
}

impl av1::Accelerator for Accelerator {
    type Picture = Picture;
    type Error = Error;
    fn configure(&mut self, s: &SequenceHeader) -> Result<(), Error> {
        if s.max_frame_width < 128 || s.max_frame_height < 128 {
            return Err(Error::Unsupported("AV1 below 128x128"));
        }
        self.configure_pool(
            Codec::Av1,
            s.color.bit_depth,
            [s.max_frame_width, s.max_frame_height],
            8,
        )
    }
    fn new_picture(&mut self, _: &FrameHeader) -> Result<Picture, Error> {
        self.picture()
    }
    fn decode_frame(
        &mut self,
        picture: &Picture,
        p: &av1::FrameParams<'_, Picture>,
        groups: &[TileGroup<'_>],
    ) -> Result<(), Error> {
        let (s, h) = (p.sequence, p.header);
        if h.size.use_superres {
            return Err(Error::Unsupported("AV1 super-resolution"));
        }
        let mut map = [0xff; 8];
        for (to, slot) in map.iter_mut().zip(&p.slots) {
            if let Some(slot) = slot {
                *to = picture.reference(slot.picture)?;
            }
        }
        let mut refs = [Reference {
            index: 0xff,
            ..Default::default()
        }; 7];
        if !h.frame_type.is_intra() {
            for (i, &index) in h.ref_frame_idx.iter().enumerate() {
                let r = p.slots[usize::from(index)]
                    .as_ref()
                    .ok_or(av1::Error::MissingReference)?;
                let gm = &h.global_motion[i + 1];
                refs[i] = Reference {
                    width: r.state.size.upscaled_width,
                    height: r.state.size.frame_height,
                    transform: gm.params,
                    motion: u8::from(!gm.warp_valid) | (gm.gm_type << 1),
                    index,
                    reserved: 0,
                };
            }
        }
        let (t, l, q, c, r, seg) = (
            &h.tile_info,
            &h.loop_filter,
            &h.quantization,
            &h.cdef,
            &h.loop_restoration,
            &h.segmentation,
        );
        let log_y = u16::from(r.unit_shift) + 6;
        let log_uv = log_y - u16::from(r.uv_shift);
        let strengths =
            |pri: [u8; 8], sec: [u8; 8]| std::array::from_fn(|i| pri[i] | (sec[i] << 6));
        let params = Params {
            width: h.size.upscaled_width,
            height: h.size.frame_height,
            max_width: s.max_frame_width,
            max_height: s.max_frame_height,
            current: picture.index(),
            denom: h.size.superres_denom.try_into()?,
            depth: s.color.bit_depth,
            profile: s.seq_profile,
            cols: t.cols().try_into()?,
            rows: t.rows().try_into()?,
            context: t.context_update_tile_id.try_into()?,
            widths: dimensions(&t.col_widths_sb)?,
            heights: dimensions(&t.row_heights_sb)?,
            tools: u32::from(s.use_128x128_superblock)
                | (u32::from(s.enable_intra_edge_filter) << 1)
                | (u32::from(s.enable_interintra_compound) << 2)
                | (u32::from(s.enable_masked_compound) << 3)
                | (u32::from(h.allow_warped_motion) << 4)
                | (u32::from(s.enable_dual_filter) << 5)
                | (u32::from(s.enable_jnt_comp) << 6)
                | (u32::from(h.allow_screen_content_tools) << 7)
                | (u32::from(h.force_integer_mv) << 8)
                | (u32::from(s.enable_cdef) << 9)
                | (u32::from(s.enable_restoration) << 10)
                | (u32::from(s.film_grain_params_present) << 11)
                | (u32::from(h.allow_intrabc) << 12)
                | (u32::from(h.allow_high_precision_mv) << 13)
                | (u32::from(h.is_motion_mode_switchable) << 14)
                | (u32::from(s.enable_filter_intra) << 15)
                | (u32::from(h.disable_frame_end_update_cdf) << 16)
                | (u32::from(h.disable_cdf_update) << 17)
                | (u32::from(h.reference_select) << 18)
                | (u32::from(h.skip_mode_present) << 19)
                | (u32::from(h.reduced_tx_set) << 20)
                | (u32::from(h.size.use_superres) << 21)
                | (u32::from(h.tx_mode) << 22)
                | (u32::from(h.use_ref_frame_mvs) << 24)
                | (u32::from(s.enable_ref_frame_mvs) << 25)
                | (u32::from(h.refresh_frame_flags != 0) << 26),
            format: h.frame_type.code()
                | (u8::from(h.show_frame) << 2)
                | (u8::from(h.showable_frame) << 3)
                | (3 << 4),
            primary: h.primary_ref_frame,
            order: h.order_hint,
            order_bits: s.order_hint_bits.try_into()?,
            refs,
            map,
            level: l.level,
            sharp: l.sharpness,
            filter: u8::from(l.delta_enabled)
                | (u8::from(l.delta_update) << 1)
                | (u8::from(h.delta_lf_multi) << 2)
                | (u8::from(h.delta_lf_present) << 3),
            ref_delta: l.ref_deltas,
            mode_delta: l.mode_deltas,
            delta_res: h.delta_lf_res,
            restoration: r.frame_restoration_type,
            log_size: [log_y, log_uv, log_uv],
            reserved: 0,
            quant: u8::from(h.delta_q_present) | (h.delta_q_res << 1),
            base: q.base_q_idx,
            deltas: [
                q.delta_q_y_dc,
                q.delta_q_u_dc,
                q.delta_q_v_dc,
                q.delta_q_u_ac,
                q.delta_q_v_ac,
            ],
            matrix: if q.using_qmatrix {
                [q.qm_y, q.qm_u, q.qm_v]
            } else {
                [0xff; 3]
            },
            unused: 0,
            cdef: c.damping_minus_3 | (c.bits << 2),
            y: strengths(c.y_pri_strength, c.y_sec_strength),
            uv: strengths(c.uv_pri_strength, c.uv_sec_strength),
            interp: h.interpolation_filter,
            seg: u8::from(seg.enabled)
                | (u8::from(seg.update_map) << 1)
                | (u8::from(seg.update_data) << 2)
                | (u8::from(seg.temporal_update) << 3),
            padding: [0; 3],
            mask: seg.features.enabled.map(|row| {
                row.into_iter()
                    .enumerate()
                    .fold(0, |bits, (i, on)| bits | (u8::from(on) << i))
            }),
            data: seg.features.data,
            grain: Grain::from_header(&h.film_grain, s.color.matrix_coefficients == 0),
            reserved32: 0,
            feedback: picture.feedback(),
        };
        let mut data = Vec::new();
        let mut tiles = Vec::new();
        for group in groups {
            for tile in &group.tiles {
                let offset = tile.offset as usize;
                let bytes = group
                    .data
                    .get(offset..offset + tile.size as usize)
                    .ok_or(Error::BadData("AV1 tile outside group"))?;
                tiles.push(Tile {
                    offset: data.len().try_into()?,
                    size: tile.size,
                    row: tile.row.try_into()?,
                    column: tile.column.try_into()?,
                    reserved: 0,
                    anchor: 0xff,
                    padding: 0,
                });
                data.extend_from_slice(bytes);
            }
        }
        if tiles.is_empty() {
            return Err(Error::BadData("no AV1 tiles"));
        }
        data.resize(data.len().next_multiple_of(128), 0);
        picture.submit_buffers(params.as_bytes(), None, &data, tiles.as_bytes())
    }
}
