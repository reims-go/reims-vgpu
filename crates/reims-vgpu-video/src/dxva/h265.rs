//! DXVA_PicParams_HEVC and DXVA_Qmatrix_HEVC (dxva.h).
use super::*;
use crate::codec::{
    PictureRole,
    hevc::nal::{is_idr, is_irap},
};
use zerocopy::{Immutable, IntoBytes};

#[repr(C, packed)]
#[derive(Immutable, IntoBytes)]
struct Params {
    width: u16,
    height: u16,
    format: u16,
    current: u8,
    buffering: u8,
    cb: u8,
    cb_diff: u8,
    tb: u8,
    tb_diff: u8,
    inter: u8,
    intra: u8,
    short: u8,
    long: u8,
    l0: u8,
    l1: u8,
    qp: i8,
    delta_pocs: u8,
    bits: u16,
    reserved: u16,
    tools: u32,
    flags: u32,
    cb_qp: i8,
    cr_qp: i8,
    columns: u8,
    rows: u8,
    widths: [u16; 19],
    heights: [u16; 21],
    delta_depth: u8,
    beta: i8,
    tc: i8,
    merge: u8,
    poc: i32,
    list: [u8; 15],
    unused: u8,
    orders: [i32; 15],
    sets: [[u8; 8]; 3],
    padding: u32,
    feedback: u32,
}
const _: () = assert!(size_of::<Params>() == 232);

#[repr(C)]
#[derive(Immutable, IntoBytes)]
struct Matrix {
    small: [[u8; 16]; 6],
    medium: [[u8; 64]; 6],
    large: [[u8; 64]; 6],
    largest: [[u8; 64]; 2],
    dc: [u8; 6],
    dc32: [u8; 2],
}

fn tiles<const N: usize>(sizes: &[u32]) -> Result<[u16; N], Error> {
    let mut out = [0; N];
    if sizes.len() > N + 1 {
        return Err(Error::Unsupported("too many HEVC tiles"));
    }
    for (to, &n) in out.iter_mut().zip(sizes) {
        *to = n
            .checked_sub(1)
            .ok_or(Error::BadData("empty HEVC tile"))?
            .try_into()?;
    }
    Ok(out)
}

impl hevc::Accelerator for Accelerator {
    type Picture = Picture;
    type Error = Error;
    fn configure(&mut self, s: &hevc::sps::Sps, refs: usize) -> Result<(), Error> {
        if s.chroma_format_idc != 1
            || s.bit_depth_luma_minus8 != s.bit_depth_chroma_minus8
            || hevc::is_range_extensions(s)
        {
            return Err(Error::Unsupported("expected HEVC Main or Main 10"));
        }
        self.configure_pool(
            Codec::Hevc,
            8 + s.bit_depth_luma_minus8,
            [s.pic_width_in_luma_samples, s.pic_height_in_luma_samples],
            refs,
        )
    }
    fn new_picture(&mut self, _: PictureRole) -> Result<Picture, Error> {
        self.picture()
    }
    fn decode_picture(
        &mut self,
        picture: &Picture,
        p: &hevc::PictureParams<'_, Picture>,
        slices: &[hevc::SliceParams<'_>],
    ) -> Result<(), Error> {
        let (s, b, h) = (p.sps, p.pps, p.header);
        let mut list = [0xff; 15];
        let mut orders = [0; 15];
        if p.references.len() > 15 {
            return Err(Error::Invalid("HEVC DPB overflow"));
        }
        for (i, r) in p.references.iter().enumerate() {
            list[i] = picture.reference(r.picture)? | (u8::from(r.long_term) << 7);
            orders[i] = r.poc;
        }
        let mut sets = [[0xff; 8]; 3];
        for (out, set) in sets.iter_mut().zip(&p.current_sets) {
            if set.len() > 8 {
                return Err(Error::Invalid("HEVC reference set overflow"));
            }
            for (slot, &i) in out.iter_mut().zip(set) {
                *slot = i.try_into()?;
            }
        }
        let pcm = s.pcm.unwrap_or_default();
        let cb = s.log2_min_luma_coding_block_size_minus3;
        let params = Params {
            width: (s.pic_width_in_luma_samples >> (3 + cb)).try_into()?,
            height: (s.pic_height_in_luma_samples >> (3 + cb)).try_into()?,
            format: 1
                | (u16::from(s.bit_depth_luma_minus8) << 3)
                | (u16::from(s.bit_depth_chroma_minus8) << 6)
                | (u16::from(s.log2_max_pic_order_cnt_lsb_minus4) << 9),
            current: picture.index(),
            buffering: s.highest_ordering().max_dec_pic_buffering_minus1,
            cb,
            cb_diff: s.log2_diff_max_min_luma_coding_block_size,
            tb: s.log2_min_luma_transform_block_size_minus2,
            tb_diff: s.log2_diff_max_min_luma_transform_block_size,
            inter: s.max_transform_hierarchy_depth_inter,
            intra: s.max_transform_hierarchy_depth_intra,
            short: s.short_term_ref_pic_sets.len().try_into()?,
            long: s.long_term_ref_pics.len().try_into()?,
            l0: b.num_ref_idx_l0_default_active_minus1,
            l1: b.num_ref_idx_l1_default_active_minus1,
            qp: b.init_qp_minus26,
            delta_pocs: h.st_rps_reference_delta_pocs.try_into()?,
            bits: h.st_rps_bits.try_into()?,
            reserved: 0,
            tools: u32::from(s.scaling_list_enabled_flag)
                | (u32::from(s.amp_enabled_flag) << 1)
                | (u32::from(s.sample_adaptive_offset_enabled_flag) << 2)
                | (u32::from(s.pcm.is_some()) << 3)
                | (u32::from(pcm.sample_bit_depth_luma_minus1) << 4)
                | (u32::from(pcm.sample_bit_depth_chroma_minus1) << 8)
                | (u32::from(pcm.log2_min_luma_coding_block_size_minus3) << 12)
                | (u32::from(pcm.log2_diff_max_min_luma_coding_block_size) << 14)
                | (u32::from(pcm.loop_filter_disabled_flag) << 16)
                | (u32::from(s.long_term_ref_pics_present_flag) << 17)
                | (u32::from(s.sps_temporal_mvp_enabled_flag) << 18)
                | (u32::from(s.strong_intra_smoothing_enabled_flag) << 19)
                | (u32::from(b.dependent_slice_segments_enabled_flag) << 20)
                | (u32::from(b.output_flag_present_flag) << 21)
                | (u32::from(b.num_extra_slice_header_bits) << 22)
                | (u32::from(b.sign_data_hiding_enabled_flag) << 25)
                | (u32::from(b.cabac_init_present_flag) << 26),
            flags: u32::from(b.constrained_intra_pred_flag)
                | (u32::from(b.transform_skip_enabled_flag) << 1)
                | (u32::from(b.cu_qp_delta_enabled_flag) << 2)
                | (u32::from(b.pps_slice_chroma_qp_offsets_present_flag) << 3)
                | (u32::from(b.weighted_pred_flag) << 4)
                | (u32::from(b.weighted_bipred_flag) << 5)
                | (u32::from(b.transquant_bypass_enabled_flag) << 6)
                | (u32::from(b.tiles_enabled_flag) << 7)
                | (u32::from(b.entropy_coding_sync_enabled_flag) << 8)
                | (u32::from(b.uniform_spacing_flag) << 9)
                | (u32::from(b.loop_filter_across_tiles_enabled_flag) << 10)
                | (u32::from(b.pps_loop_filter_across_slices_enabled_flag) << 11)
                | (u32::from(b.deblocking_filter_override_enabled_flag) << 12)
                | (u32::from(b.pps_deblocking_filter_disabled_flag) << 13)
                | (u32::from(b.lists_modification_present_flag) << 14)
                | (u32::from(b.slice_segment_header_extension_present_flag) << 15)
                | (u32::from(is_irap(h.nal_unit_type)) << 16)
                | (u32::from(is_idr(h.nal_unit_type)) << 17)
                | (u32::from(p.intra_only) << 18),
            cb_qp: b.pps_cb_qp_offset,
            cr_qp: b.pps_cr_qp_offset,
            columns: b.num_tile_columns_minus1,
            rows: b.num_tile_rows_minus1,
            widths: tiles(&b.column_widths(s)?)?,
            heights: tiles(&b.row_heights(s)?)?,
            delta_depth: b.diff_cu_qp_delta_depth,
            beta: b.pps_beta_offset_div2,
            tc: b.pps_tc_offset_div2,
            merge: b.log2_parallel_merge_level_minus2,
            poc: p.poc,
            list,
            unused: 0,
            orders,
            sets,
            padding: 0,
            feedback: picture.feedback(),
        };
        let matrix = p.scaling_lists.as_ref().map(|m| Matrix {
            small: m.list_4x4,
            medium: m.list_8x8,
            large: m.list_16x16,
            largest: [m.list_32x32[0], m.list_32x32[3]],
            dc: m.dc_16x16,
            dc32: [m.dc_32x32[0], m.dc_32x32[3]],
        });
        picture.submit(
            params.as_bytes(),
            matrix.as_ref().map(IntoBytes::as_bytes),
            slices.iter().map(|a| a.nal),
            true,
        )
    }
}
