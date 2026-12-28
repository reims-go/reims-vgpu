//! DXVA_PicParams_H264 and DXVA_Qmatrix_H264 (dxva.h), frame pictures, short slices.
use super::*;
use crate::codec::{PictureRole, h264::slice::SliceType};
use zerocopy::{Immutable, IntoBytes};

#[repr(C, packed)]
#[derive(Immutable, IntoBytes)]
struct Params {
    width_minus1: u16,
    height_minus1: u16,
    current: u8,
    references: u8,
    flags: u16,
    depths: [u8; 2],
    reserved: u16,
    feedback: u32,
    list: [u8; 16],
    poc: [i32; 2],
    orders: [[i32; 2]; 16],
    qs: i8,
    cb: i8,
    cr: i8,
    continuation: u8,
    qp: i8,
    l0: u8,
    l1: u8,
    reserved_a: u8,
    numbers: [u16; 16],
    used: u32,
    missing: u16,
    frame: u16,
    frame_bits: u8,
    poc_type: u8,
    poc_bits: u8,
    zero: u8,
    direct: u8,
    cabac: u8,
    bottom: u8,
    groups: u8,
    map: u8,
    deblock: u8,
    redundant: u8,
    reserved_b: u8,
    change_rate: u16,
    group_map: [u8; 810],
}
const _: () = assert!(size_of::<Params>() == 1040);

impl h264::Accelerator for Accelerator {
    type Picture = Picture;
    type Error = Error;
    fn configure(&mut self, s: &h264::sps::Sps, refs: usize) -> Result<(), Error> {
        if s.chroma_format_idc != 1
            || s.bit_depth_luma_minus8 != 0
            || s.bit_depth_chroma_minus8 != 0
            || !s.frame_mbs_only_flag
        {
            return Err(Error::Unsupported(
                "expected progressive H.264 4:2:0 at 8 bits",
            ));
        }
        self.configure_pool(Codec::H264, 8, [s.coded_width(), s.coded_height()], refs)
    }
    fn new_picture(&mut self, _: PictureRole) -> Result<Picture, Error> {
        self.picture()
    }
    fn conceal(&mut self, from: &Picture) -> Result<Option<Picture>, Error> {
        Ok(Some(from.clone()))
    }
    fn decode_picture(
        &mut self,
        picture: &Picture,
        p: &h264::PictureParams<'_, Picture>,
        slices: &[h264::SliceParams<'_, Picture>],
    ) -> Result<(), Error> {
        let (s, b, h) = (p.sps, p.pps, p.header);
        let mut list = [0xff; 16];
        let mut numbers = [0; 16];
        let mut orders = [[0; 2]; 16];
        let mut used = 0;
        if p.references.len() > 16 {
            return Err(Error::Invalid("H.264 DPB overflow"));
        }
        for (i, r) in p.references.iter().enumerate() {
            list[i] = picture.reference(r.picture)? | (u8::from(r.long_term) << 7);
            numbers[i] = r.frame_idx.try_into()?;
            orders[i] = [r.top_poc, r.bottom_poc];
            used |= 3 << (2 * i);
        }
        let intra = slices
            .iter()
            .all(|a| matches!(a.header.slice_type, SliceType::I | SliceType::Si));
        let params = Params {
            width_minus1: s.pic_width_in_mbs_minus1,
            height_minus1: s.pic_height_in_map_units_minus1,
            current: picture.index(),
            references: s.max_num_ref_frames,
            // 4:2:0, consecutive macroblocks, frame-only sequence.
            flags: (1 << 4)
                | (u16::from(h.nal_ref_idc != 0) << 6)
                | (u16::from(b.constrained_intra_pred_flag) << 7)
                | (u16::from(b.weighted_pred_flag) << 8)
                | (u16::from(b.weighted_bipred_idc) << 9)
                | (1 << 11)
                | (1 << 12)
                | (u16::from(b.transform_8x8_mode_flag) << 13)
                | (u16::from(s.level_idc >= 31) << 14)
                | (u16::from(intra) << 15),
            depths: [0; 2],
            reserved: 3,
            feedback: picture.feedback(),
            list,
            poc: [p.top_poc, p.bottom_poc],
            orders,
            qs: b.pic_init_qs_minus26,
            cb: b.chroma_qp_index_offset,
            cr: b.second_chroma_qp_index_offset,
            continuation: 1,
            qp: b.pic_init_qp_minus26,
            l0: b.num_ref_idx_l0_default_active_minus1,
            l1: b.num_ref_idx_l1_default_active_minus1,
            reserved_a: 0,
            numbers,
            used,
            missing: 0,
            frame: h.frame_num.try_into()?,
            frame_bits: s.log2_max_frame_num_minus4,
            poc_type: s.pic_order_cnt_type,
            poc_bits: s.log2_max_pic_order_cnt_lsb_minus4,
            zero: s.delta_pic_order_always_zero_flag.into(),
            direct: s.direct_8x8_inference_flag.into(),
            cabac: b.entropy_coding_mode_flag.into(),
            bottom: b.bottom_field_pic_order_in_frame_present_flag.into(),
            groups: 0,
            map: 0,
            deblock: b.deblocking_filter_control_present_flag.into(),
            redundant: b.redundant_pic_cnt_present_flag.into(),
            reserved_b: 0,
            change_rate: 0,
            group_map: [0; 810],
        };
        let mut matrix = [0; 224];
        matrix[..96].copy_from_slice(p.scaling_lists.lists_4x4.as_flattened());
        matrix[96..].copy_from_slice(p.scaling_lists.lists_8x8[..2].as_flattened());
        picture.submit(
            params.as_bytes(),
            Some(&matrix),
            slices.iter().map(|a| a.nal),
            true,
        )
    }
}
