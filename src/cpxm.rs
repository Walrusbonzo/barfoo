//! DVD-Audio copy protection: CPPM and CPRM, ported from libdvdcss's cpxm.c,
//! css.c and libdvdcpxm.c (and the DVD-Audio variant libdvdcpxm.cpp).
//!
//! The MKB file on the disc is not the key: process_mkb walks its records and
//! mixes them with the player's device keys and with the album id (CPPM) or the
//! media id (CPRM), and those ids only come off the original disc through the
//! CD-ROM drive (crate::cdrom): report_agid/send_challenge/report_key1 for
//! the bus key, read_disc_key for the album id, read_cprm_media_id for the
//! media id. So open() needs the disc in the drive; without it the media key
//! is unknown and the ISO cannot be decrypted.
//!
//! The C2 cypher (c2_init's sbox tables, c2_enc/c2_dec/c2_g) is a 32-bit
//! Feistel variant. Sectors keep their subkey in the clear: CPPM chains
//! header words with c2_g and decrypts with c2_dcbc; CPRM seeds from the
//! title key and decrypts with c2_ecbc, the seed being the title key plus
//! the ASF offset, guessed when the drive's answer was wrong.

use anyhow::{bail, Result};

// what the drive reports for the disc
const NONE: u8 = 0;
const CPPM: u8 = 1;
const CPRM: u8 = 2;

const KEY_SIZE: usize = 5; // the drive's keys
const DISCKEY_SIZE: usize = 2048; // the disc key read off the disc
const SECTOR: usize = 2048;
const ENC_SIZE: usize = 1920; // the scrambled tail of a sector
const ENC_OFF: usize = SECTOR - ENC_SIZE;
const CPRM_PACK: usize = 24576; // CPRM_MKB_PACK_SIZE
const CPRM_MKB_SIZE: usize = 16 * CPRM_PACK - 16;
const MASK: u64 = 0x0000ffffffffffffff;
const CCI: usize = 20; // the scrambling control and CCI byte

#[derive(Clone, Copy, Debug)]
pub(crate) struct Cpxm {
    cps: u8, // 0 none, 1 CPPM, 2 CPRM: what the drive reports for the disc
    media_key: u64, // 48 bits, what every sector key derives from
    id_album: u64, // CPPM: from the shuffled disc key
    #[allow(dead_code)]
    id_media: u64, // CPRM: from the media id the drive reports
    vr_k_t: u64, // CPRM: the decrypted title key, seed of the sector keys
    apstb: u64, // CPRM: the ASF offset the sector keys add
}

const SBOX: [u8; 256] = [
    0x3a, 0xd0, 0x9a, 0xb6, 0xf5, 0xc1, 0x16, 0xb7, 0x58, 0xf6, 0xed, 0xe6,
    0xd9, 0x8c, 0x57, 0xfc, 0xfd, 0x4b, 0x9b, 0x47, 0x0e, 0x8e, 0xff, 0xf3,
    0xbb, 0xba, 0x0a, 0x80, 0x15, 0xd7, 0x2b, 0x36, 0x6a, 0x43, 0x5a, 0x89,
    0xb4, 0x5d, 0x71, 0x19, 0x8f, 0xa0, 0x88, 0xb8, 0xe8, 0x8a, 0xc3, 0xae,
    0x7c, 0x4e, 0x3d, 0xb5, 0x96, 0xcc, 0x21, 0x00, 0x1a, 0x6b, 0x12, 0xdb,
    0x1f, 0xe4, 0x11, 0x9d, 0xd3, 0x93, 0x68, 0xb0, 0x7f, 0x3b, 0x52, 0xb9,
    0x94, 0xdd, 0xa5, 0x1b, 0x46, 0x60, 0x31, 0xec, 0xc9, 0xf8, 0xe9, 0x5e,
    0x13, 0x98, 0xbf, 0x27, 0x56, 0x08, 0x91, 0xe3, 0x6f, 0x20, 0x40, 0xb2,
    0x2c, 0xce, 0x02, 0x10, 0xe0, 0x18, 0xd5, 0x6c, 0xde, 0xcd, 0x87, 0x79,
    0xaf, 0xa9, 0x26, 0x50, 0xf2, 0x33, 0x92, 0x6e, 0xc0, 0x3f, 0x39, 0x41,
    0xaa, 0x5b, 0x7d, 0x24, 0x03, 0xd6, 0x2f, 0xeb, 0x0b, 0x99, 0x86, 0x4c,
    0x51, 0x45, 0x8d, 0x2e, 0xef, 0x07, 0x7b, 0xe2, 0x4d, 0x7a, 0xfe, 0x25,
    0x5c, 0x29, 0xa2, 0xa8, 0xb1, 0xf0, 0xb3, 0xc4, 0x30, 0x7e, 0x63, 0x38,
    0xcb, 0xf4, 0x4f, 0xd1, 0xdf, 0x44, 0x32, 0xdc, 0x17, 0x5f, 0x66, 0x2a,
    0x81, 0x9e, 0x77, 0x4a, 0x65, 0x67, 0x34, 0xfa, 0x54, 0x1e, 0x14, 0xbe,
    0x04, 0xf1, 0xa7, 0x9c, 0x8b, 0x37, 0xee, 0x85, 0xab, 0x22, 0x0f, 0x69,
    0xc5, 0xd4, 0x05, 0x84, 0xa4, 0x73, 0x42, 0xa1, 0x64, 0xe1, 0x70, 0x83,
    0x90, 0xc2, 0x48, 0x0d, 0x61, 0x1c, 0xc6, 0x72, 0xfb, 0x76, 0x74, 0xe7,
    0x01, 0xd8, 0xc8, 0xd2, 0x75, 0xa3, 0xcf, 0x28, 0x82, 0x1d, 0x49, 0x35,
    0xc7, 0xbd, 0xca, 0xa6, 0xac, 0x0c, 0x62, 0xad, 0xf9, 0x3c, 0xea, 0x2d,
    0x59, 0xda, 0x3e, 0x97, 0x6d, 0x09, 0xf7, 0x55, 0xe5, 0x23, 0x53, 0x9f,
    0x06, 0xbc, 0x95, 0x78,
];
const SBOX_F: [u32; 256] = [
    0xcf22be3a, 0x647f6bd1, 0x4d36ff98, 0xfdb3a7b5, 0xf0db21f1, 0x205d49c4, 0x7fa7e610, 0xf993a5b0,
    0x466e7a50, 0xfcbb27ff, 0x90d811e7, 0xbcb907ed, 0x405e79d5, 0x15f4d381, 0x7a8f6459, 0xd4fa33f3,
    0xd0da31ed, 0x0a0c5c5a, 0x4916fd89, 0x3a8d4454, 0x1fa4d61a, 0x1db4d79b, 0xd89a35e9, 0xe81b2de4,
    0xc912bda3, 0xcd32bfa3, 0x0f24de10, 0x2575cb9b, 0x73c7e009, 0x789f65ca, 0x8b009c35, 0xffa3a629,
    0x8e281e4a, 0x2a0d4c62, 0x4e2e7e78, 0x0154d9aa, 0xf5f3a390, 0x52ce7078, 0xe24b2857, 0x4346f83e,
    0x1994d5a7, 0xa5718b89, 0x0574dba2, 0xc572bb93, 0x84781bc4, 0x0d34dfa7, 0x281d4ded, 0x9db09781,
    0xd6ea324c, 0x1eac567f, 0xd3c2b00f, 0xf1d3a186, 0x7db7e7a2, 0x14fc53f9, 0xa3418817, 0x2765ca37,
    0x4f26fe22, 0x8a081c52, 0x6f27ee28, 0x481e7de0, 0x5b86f423, 0xb4f903d9, 0x6347e82f, 0x51d6f1a2,
    0x681f6d93, 0x6917edd2, 0x86681a2a, 0xe573abf3, 0xda8a343b, 0xcb02bc7e, 0x6e2f6e14, 0xc152b9fe,
    0x75f7e3dc, 0x50de7194, 0xb1d181ef, 0x4b06fc50, 0x3ead460a, 0xa6690a2d, 0xe343a87f, 0x94f813a3,
    0x005c5999, 0xc47a3ba9, 0x805819bb, 0x5eae760d, 0x6b07ec47, 0x4576fbcd, 0xd992b5e9, 0xbb818470,
    0x7eaf660e, 0x0764da51, 0x6157e9cb, 0xa8190db8, 0x9a881433, 0xa7618a7d, 0x266d4a1e, 0xed33afed,
    0x97e0924c, 0x1cbc57af, 0x2f25ce60, 0x6767ea73, 0xa4790b84, 0x4766fa7d, 0x70df61b3, 0x96e8120b,
    0x5cbe77b6, 0x10dc51a4, 0x3995c5ed, 0xc24a3812, 0x999095c3, 0x815099c4, 0xbfa18648, 0x666f6a3f,
    0xec3b2f82, 0xeb03ac42, 0x6d37efe0, 0x9ea8161d, 0x247d4bb4, 0xdb82b44a, 0xc342b84f, 0x224d4836,
    0x8d309fd2, 0x4a0e7c22, 0xd2ca3007, 0xb7e1825f, 0x2b05cc7f, 0x7cbf67ab, 0x9b809451, 0x88181d94,
    0x0b04dc8b, 0x4156f918, 0x3db5c704, 0x16ec52cf, 0x624f68d5, 0x32cd40c0, 0x11d4d10b, 0x9fa096a9,
    0x98981567, 0x3b85c48e, 0xca0a3cf1, 0xac390f69, 0x12cc50c1, 0xce2a3ef7, 0xdcba3770, 0xb3c180aa,
    0x56ee72cc, 0x834098b8, 0xad318f30, 0x85709b3b, 0xe153a925, 0xe47b2b65, 0xe913ad25, 0x34fd4353,
    0xe763aaa8, 0xdeaa36e7, 0xaa090cf9, 0xc762baa3, 0x081c5d57, 0xf4fb2369, 0x1a8c54d1, 0x605f694e,
    0x589e757f, 0x36ed42e5, 0xef23ae90, 0x54fe737f, 0x7b87e4b3, 0x5a8e74fa, 0xbea906c0, 0x8f209e8d,
    0x2155c929, 0x5db6f737, 0xfa8b24dd, 0x0e2c5ee1, 0xb2c900c9, 0xba8904ca, 0xf7e3a29a, 0xcc3a3f55,
    0x76ef62e4, 0x5fa6f6af, 0x77e7e2a6, 0xddb2b70d, 0x37e5c2b0, 0xe05b2944, 0xb9918511, 0x55f6f32b,
    0x0914dd33, 0xfb83a48e, 0x9cb81754, 0x31d5c13e, 0x89109d17, 0xaf218e9f, 0x1b84d4b1, 0x824818d6,
    0x30dd4105, 0x74ff6315, 0x33c5c0c7, 0x35f5c347, 0xb5f18360, 0xea0b2cb6, 0x2e2d4e84, 0xa1518966,
    0xb6e902ac, 0xa0590928, 0xe66b2aba, 0x2915cd48, 0x6577eb5c, 0x2c3d4f0f, 0x066c5a86, 0x13c4d0c2,
    0xa24908b1, 0x57e6f2cd, 0x3cbd4714, 0xee2b2ea1, 0xc81a3d2f, 0xfeab26a3, 0xf6eb22a2, 0xb8990530,
    0x2345c8d9, 0x447e7b01, 0x047c5b12, 0x6c3f6f09, 0xf2cb20a9, 0xa9118d7e, 0x189c5511, 0x87609af7,
    0x2d35cf62, 0x53c6f0fc, 0x024c58ab, 0xf3c3a0d6, 0x389d4523, 0xd1d2b158, 0x0c3c5f2c, 0xbdb18741,
    0x95f09344, 0x17e4d2e5, 0xae290e88, 0x91d09146, 0xc05a3915, 0xd7e2b2d1, 0x8c381f04, 0x93c090c2,
    0x424e78a9, 0x4c3e7f2b, 0xdfa2b6cc, 0x7997e564, 0x92c81099, 0x0344d8fc, 0xf89b2501, 0x72cf60a2,
    0xb0d9011d, 0xab018cda, 0x6a0f6ca9, 0x5996f564, 0x3fa5c6fa, 0xd5f2b341, 0x71d7e16b, 0xc66a3a87,
];
const TAB0: [u8; 256] = [
    0xb7, 0xf4, 0x82, 0x57, 0xda, 0x4d, 0xdb, 0xe2, 0x2f, 0x52, 0x1a, 0xa8,
    0x68, 0x5a, 0x8a, 0xff, 0xfb, 0x0e, 0x6d, 0x35, 0xf7, 0x5c, 0x76, 0x12,
    0xce, 0x25, 0x79, 0x29, 0x39, 0x62, 0x08, 0x24, 0xa5, 0x85, 0x7b, 0x56,
    0x01, 0x23, 0x68, 0xcf, 0x0a, 0xe2, 0x5a, 0xed, 0x3d, 0x59, 0xb0, 0xa9,
    0xb0, 0x2c, 0xf2, 0xb8, 0xef, 0x32, 0xa9, 0x40, 0x80, 0x71, 0xaf, 0x1e,
    0xde, 0x8f, 0x58, 0x88, 0xb8, 0x3a, 0xd0, 0xfc, 0xc4, 0x1e, 0xb5, 0xa0,
    0xbb, 0x3b, 0x0f, 0x01, 0x7e, 0x1f, 0x9f, 0xd9, 0xaa, 0xb8, 0x3d, 0x9d,
    0x74, 0x1e, 0x25, 0xdb, 0x37, 0x56, 0x8f, 0x16, 0xba, 0x49, 0x2b, 0xac,
    0xd0, 0xbd, 0x95, 0x20, 0xbe, 0x7a, 0x28, 0xd0, 0x51, 0x64, 0x63, 0x1c,
    0x7f, 0x66, 0x10, 0xbb, 0xc4, 0x56, 0x1a, 0x04, 0x6e, 0x0a, 0xec, 0x9c,
    0xd6, 0xe8, 0x9a, 0x7a, 0xcf, 0x8c, 0xdb, 0xb1, 0xef, 0x71, 0xde, 0x31,
    0xff, 0x54, 0x3e, 0x5e, 0x07, 0x69, 0x96, 0xb0, 0xcf, 0xdd, 0x9e, 0x47,
    0xc7, 0x96, 0x8f, 0xe4, 0x2b, 0x59, 0xc6, 0xee, 0xb9, 0x86, 0x9a, 0x64,
    0x84, 0x72, 0xe2, 0x5b, 0xa2, 0x96, 0x58, 0x99, 0x50, 0x03, 0xf5, 0x38,
    0x4d, 0x02, 0x7d, 0xe7, 0x7d, 0x75, 0xa7, 0xb8, 0x67, 0x87, 0x84, 0x3f,
    0x1d, 0x11, 0xe5, 0xfc, 0x1e, 0xd3, 0x83, 0x16, 0xa5, 0x29, 0xf6, 0xc7,
    0x15, 0x61, 0x29, 0x1a, 0x43, 0x4f, 0x9b, 0xaf, 0xc5, 0x87, 0x34, 0x6c,
    0x0f, 0x3b, 0xa8, 0x1d, 0x45, 0x58, 0x25, 0xdc, 0xa8, 0xa3, 0x3b, 0xd1,
    0x79, 0x1b, 0x48, 0xf2, 0xe9, 0x93, 0x1f, 0xfc, 0xdb, 0x2a, 0x90, 0xa9,
    0x8a, 0x3d, 0x39, 0x18, 0xa3, 0x8e, 0x58, 0x6c, 0xe0, 0x12, 0xbb, 0x25,
    0xcd, 0x71, 0x22, 0xa2, 0x64, 0xc6, 0xe7, 0xfb, 0xad, 0x94, 0x77, 0x04,
    0x9a, 0x39, 0xcf, 0x7c,
];
const TAB1: [u8; 256] = [
    0x8c, 0x47, 0xb0, 0xe1, 0xeb, 0xfc, 0xeb, 0x56, 0x10, 0xe5, 0x2c, 0x1a,
    0x5d, 0xef, 0xbe, 0x4f, 0x08, 0x75, 0x97, 0x4b, 0x0e, 0x25, 0x8e, 0x6e,
    0x39, 0x5a, 0x87, 0x53, 0xc4, 0x1f, 0xf4, 0x5c, 0x4e, 0xe6, 0x99, 0x30,
    0xe0, 0x42, 0x88, 0xab, 0xe5, 0x85, 0xbc, 0x8f, 0xd8, 0x3c, 0x54, 0xc9,
    0x53, 0x47, 0x18, 0xd6, 0x06, 0x5b, 0x41, 0x2c, 0x67, 0x1e, 0x41, 0x74,
    0x33, 0xe2, 0xb4, 0xe0, 0x23, 0x29, 0x42, 0xea, 0x55, 0x0f, 0x25, 0xb4,
    0x24, 0x2c, 0x99, 0x13, 0xeb, 0x0a, 0x0b, 0xc9, 0xf9, 0x63, 0x67, 0x43,
    0x2d, 0xc7, 0x7d, 0x07, 0x60, 0x89, 0xd1, 0xcc, 0xe7, 0x94, 0x77, 0x74,
    0x9b, 0x7e, 0xd7, 0xe6, 0xff, 0xbb, 0x68, 0x14, 0x1e, 0xa3, 0x25, 0xde,
    0x3a, 0xa3, 0x54, 0x7b, 0x87, 0x9d, 0x50, 0xca, 0x27, 0xc3, 0xa4, 0x50,
    0x91, 0x27, 0xd4, 0xb0, 0x82, 0x41, 0x97, 0x79, 0x94, 0x82, 0xac, 0xc7,
    0x8e, 0xa5, 0x4e, 0xaa, 0x78, 0x9e, 0xe0, 0x42, 0xba, 0x28, 0xea, 0xb7,
    0x74, 0xad, 0x35, 0xda, 0x92, 0x60, 0x7e, 0xd2, 0x0e, 0xb9, 0x24, 0x5e,
    0x39, 0x4f, 0x5e, 0x63, 0x09, 0xb5, 0xfa, 0xbf, 0xf1, 0x22, 0x55, 0x1c,
    0xe2, 0x25, 0xdb, 0xc5, 0xd8, 0x50, 0x03, 0x98, 0xc4, 0xac, 0x2e, 0x11,
    0xb4, 0x38, 0x4d, 0xd0, 0xb9, 0xfc, 0x2d, 0x3c, 0x08, 0x04, 0x5a, 0xef,
    0xce, 0x32, 0xfb, 0x4c, 0x92, 0x1e, 0x4b, 0xfb, 0x1a, 0xd0, 0xe2, 0x3e,
    0xda, 0x6e, 0x7c, 0x4d, 0x56, 0xc3, 0x3f, 0x42, 0xb1, 0x3a, 0x23, 0x4d,
    0x6e, 0x84, 0x56, 0x68, 0xf4, 0x0e, 0x03, 0x64, 0xd0, 0xa9, 0x92, 0x2f,
    0x8b, 0xbc, 0x39, 0x9c, 0xac, 0x09, 0x5e, 0xee, 0xe5, 0x97, 0xbf, 0xa5,
    0xce, 0xfa, 0x28, 0x2c, 0x6d, 0x4f, 0xef, 0x77, 0xaa, 0x1b, 0x79, 0x8e,
    0x97, 0xb4, 0xc3, 0xf4,
];
const TAB2: [u8; 256] = [
    0xb7, 0x75, 0x81, 0xd5, 0xdc, 0xca, 0xde, 0x66, 0x23, 0xdf, 0x15, 0x26,
    0x62, 0xd1, 0x83, 0x77, 0xe3, 0x97, 0x76, 0xaf, 0xe9, 0xc3, 0x6b, 0x8e,
    0xda, 0xb0, 0x6e, 0xbf, 0x2b, 0xf1, 0x19, 0xb4, 0x95, 0x34, 0x48, 0xe4,
    0x37, 0x94, 0x5d, 0x7b, 0x36, 0x5f, 0x65, 0x53, 0x07, 0xe2, 0x89, 0x11,
    0x98, 0x85, 0xd9, 0x12, 0xc1, 0x9d, 0x84, 0xec, 0xa4, 0xd4, 0x88, 0xb8,
    0xfc, 0x2c, 0x79, 0x28, 0xd8, 0xdb, 0xb3, 0x1e, 0xa2, 0xf9, 0xd0, 0x44,
    0xd7, 0xd6, 0x60, 0xef, 0x14, 0xf4, 0xf6, 0x31, 0xd2, 0x41, 0x46, 0x67,
    0x0a, 0xe1, 0x58, 0x27, 0x43, 0xa3, 0xf8, 0xe0, 0xc8, 0xba, 0x5a, 0x5c,
    0x80, 0x6c, 0xc6, 0xf2, 0xe8, 0xad, 0x7d, 0x04, 0x0d, 0xb9, 0x3c, 0xc2,
    0x25, 0xbd, 0x49, 0x63, 0x8c, 0x9f, 0x51, 0xce, 0x20, 0xc5, 0xa1, 0x50,
    0x92, 0x2d, 0xdd, 0xbc, 0x8d, 0x4f, 0x9a, 0x71, 0x2f, 0x30, 0x1d, 0x73,
    0x39, 0x13, 0xfb, 0x1a, 0xcb, 0x24, 0x59, 0xfe, 0x05, 0x96, 0x57, 0x0f,
    0x1f, 0xcf, 0x54, 0xbe, 0xf5, 0x06, 0x1b, 0xb2, 0x6d, 0xd3, 0x4d, 0x32,
    0x56, 0x21, 0x33, 0x0b, 0x52, 0xe7, 0xab, 0xeb, 0xa6, 0x74, 0x00, 0x4c,
    0xb1, 0x7f, 0x82, 0x99, 0x87, 0x0e, 0x5e, 0xc0, 0x8f, 0xee, 0x6f, 0x55,
    0xf3, 0x7e, 0x08, 0x90, 0xfa, 0xb6, 0x64, 0x70, 0x47, 0x4a, 0x17, 0xa7,
    0xb5, 0x40, 0x8a, 0x38, 0xe5, 0x68, 0x3e, 0x8b, 0x69, 0xaa, 0x9b, 0x42,
    0xa5, 0x10, 0x01, 0x35, 0xfd, 0x61, 0x9e, 0xe6, 0x16, 0x9c, 0x86, 0xed,
    0xcd, 0x2e, 0xff, 0xc4, 0x5b, 0xa0, 0xae, 0xcc, 0x4b, 0x3b, 0x03, 0xbb,
    0x1c, 0x2a, 0xac, 0x0c, 0x3f, 0x93, 0xc7, 0x72, 0x7a, 0x09, 0x22, 0x3d,
    0x45, 0x78, 0xa9, 0xa8, 0xea, 0xc9, 0x6a, 0xf7, 0x29, 0x91, 0xf0, 0x02,
    0x18, 0x3a, 0x4e, 0x7c,
];
const TAB3: [u8; 288] = [
    0x73, 0x51, 0x95, 0xe1, 0x12, 0xe4, 0xc0, 0x58, 0xee, 0xf2, 0x08, 0x1b,
    0xa9, 0xfa, 0x98, 0x4c, 0xa7, 0x33, 0xe2, 0x1b, 0xa7, 0x6d, 0xf5, 0x30,
    0x97, 0x1d, 0xf3, 0x02, 0x60, 0x5a, 0x82, 0x0f, 0x91, 0xd0, 0x9c, 0x10,
    0x39, 0x7a, 0x83, 0x85, 0x3b, 0xb2, 0xb8, 0xae, 0x0c, 0x09, 0x52, 0xea,
    0x1c, 0xe1, 0x8d, 0x66, 0x4f, 0xf3, 0xda, 0x92, 0x29, 0xb9, 0xd5, 0xc5,
    0x77, 0x47, 0x22, 0x53, 0x14, 0xf7, 0xaf, 0x22, 0x64, 0xdf, 0xc6, 0x72,
    0x12, 0xf3, 0x75, 0xda, 0xd7, 0xd7, 0xe5, 0x02, 0x9e, 0xed, 0xda, 0xdb,
    0x4c, 0x47, 0xce, 0x91, 0x06, 0x06, 0x6d, 0x55, 0x8b, 0x19, 0xc9, 0xef,
    0x8c, 0x80, 0x1a, 0x0e, 0xee, 0x4b, 0xab, 0xf2, 0x08, 0x5c, 0xe9, 0x37,
    0x26, 0x5e, 0x9a, 0x90, 0x00, 0xf3, 0x0d, 0xb2, 0xa6, 0xa3, 0xf7, 0x26,
    0x17, 0x48, 0x88, 0xc9, 0x0e, 0x2c, 0xc9, 0x02, 0xe7, 0x18, 0x05, 0x4b,
    0xf3, 0x39, 0xe1, 0x20, 0x02, 0x0d, 0x40, 0xc7, 0xca, 0xb9, 0x48, 0x30,
    0x57, 0x67, 0xcc, 0x06, 0xbf, 0xac, 0x81, 0x08, 0x24, 0x7a, 0xd4, 0x8b,
    0x19, 0x8e, 0xac, 0xb4, 0x5a, 0x0f, 0x73, 0x13, 0xac, 0x9e, 0xda, 0xb6,
    0xb8, 0x96, 0x5b, 0x60, 0x88, 0xe1, 0x81, 0x3f, 0x07, 0x86, 0x37, 0x2d,
    0x79, 0x14, 0x52, 0xea, 0x73, 0xdf, 0x3d, 0x09, 0xc8, 0x25, 0x48, 0xd8,
    0x75, 0x60, 0x9a, 0x08, 0x27, 0x4a, 0x2c, 0xb9, 0xa8, 0x8b, 0x8a, 0x73,
    0x62, 0x37, 0x16, 0x02, 0xbd, 0xc1, 0x0e, 0x56, 0x54, 0x3e, 0x14, 0x5f,
    0x8c, 0x8f, 0x6e, 0x75, 0x1c, 0x07, 0x39, 0x7b, 0x4b, 0xdb, 0xd3, 0x4b,
    0x1e, 0xc8, 0x7e, 0xfe, 0x3e, 0x72, 0x16, 0x83, 0x7d, 0xee, 0xf5, 0xca,
    0xc5, 0x18, 0xf9, 0xd8, 0x68, 0xab, 0x38, 0x85, 0xa8, 0xf0, 0xa1, 0x73,
    0x9f, 0x5d, 0x19, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x33, 0x72, 0x39, 0x25, 0x67, 0x26, 0x6d, 0x71, 0x36, 0x77, 0x3c, 0x20,
    0x62, 0x23, 0x68, 0x74, 0xc3, 0x82, 0xc9, 0x15, 0x57, 0x16, 0x5d, 0x81,
];
const PERM_CHALLENGE: [[u8; 10]; 3] = [
    [ 1, 3, 0, 7, 5, 2, 9, 6, 4, 8 ],
    [ 6, 1, 9, 3, 8, 5, 7, 4, 0, 2 ],
    [ 4, 0, 3, 5, 7, 2, 8, 6, 1, 9 ],
];
const PERM_VARIANT: [[u8; 32]; 2] = [
    [ 10, 8, 14, 12, 11, 9, 15, 13, 26, 24, 30, 28, 27, 25, 31, 29, 2, 0, 6, 4, 3, 1, 7, 5, 18, 16, 22, 20, 19, 17, 23, 21 ],
    [ 18, 26, 22, 30, 2, 10, 6, 14, 16, 24, 20, 28, 0, 8, 4, 12, 19, 27, 23, 31, 3, 11, 7, 15, 17, 25, 21, 29, 1, 9, 5, 13 ],
];
const VARIANTS: [u8; 32] = [
    0xb7, 0x74, 0x85, 0xd0, 0xcc, 0xdb, 0xca, 0x73, 0x03, 0xfe, 0x31, 0x03,
    0x52, 0xe0, 0xb7, 0x42, 0x63, 0x16, 0xf2, 0x2a, 0x79, 0x52, 0xff, 0x1b,
    0x7a, 0x11, 0xca, 0x1a, 0x9b, 0x40, 0xad, 0x01,
];
const SECRET: [u8; 5] = [
    0x55, 0xd6, 0xc4, 0xc5, 0x28,
];
const CPPM_KEYS: [DeviceKey; 32] = [
    DeviceKey { col: 0, row: 18465, key: 0x006d05086b755c81 },
    DeviceKey { col: 1, row: 2332, key: 0x0097ace18dd26973 },
    DeviceKey { col: 2, row: 298, key: 0x00fefc0a25a38d42 },
    DeviceKey { col: 3, row: 18075, key: 0x000780491970db2c },
    DeviceKey { col: 4, row: 3995, key: 0x000bedd116d43484 },
    DeviceKey { col: 5, row: 22962, key: 0x00566936bcebe294 },
    DeviceKey { col: 6, row: 24520, key: 0x00dc610f649b1fc0 },
    DeviceKey { col: 7, row: 4574, key: 0x006ee01d3872c2d9 },
    DeviceKey { col: 8, row: 21174, key: 0x00d0132c376e439b },
    DeviceKey { col: 9, row: 4959, key: 0x00800faa66206922 },
    DeviceKey { col: 10, row: 14342, key: 0x009d1aa1460885c2 },
    DeviceKey { col: 11, row: 11682, key: 0x009833f21818ba33 },
    DeviceKey { col: 12, row: 4415, key: 0x00d50aa7d022045a },
    DeviceKey { col: 13, row: 4588, key: 0x0088abee7bb83a32 },
    DeviceKey { col: 14, row: 1819, key: 0x009b45eea4e7d140 },
    DeviceKey { col: 15, row: 23637, key: 0x005a49f860cca5cf },
    DeviceKey { col: 0, row: 885, key: 0x001a12793404c279 },
    DeviceKey { col: 1, row: 17159, key: 0x0061418b44cea550 },
    DeviceKey { col: 2, row: 8048, key: 0x0052bde5b73adcda },
    DeviceKey { col: 3, row: 7100, key: 0x0070a031ae493159 },
    DeviceKey { col: 4, row: 8093, key: 0x000a570636aedb61 },
    DeviceKey { col: 5, row: 20091, key: 0x00c313563e7883e9 },
    DeviceKey { col: 6, row: 1988, key: 0x0032c55f7bc42d45 },
    DeviceKey { col: 7, row: 16918, key: 0x004f854df6c1d721 },
    DeviceKey { col: 8, row: 4549, key: 0x00c0e3f0f3df33cc },
    DeviceKey { col: 9, row: 1158, key: 0x00bfca7754db5de6 },
    DeviceKey { col: 10, row: 12162, key: 0x00a964fc061af87c },
    DeviceKey { col: 11, row: 9066, key: 0x00b96d68856c45d5 },
    DeviceKey { col: 12, row: 23531, key: 0x00d2ca3cbb7d13cc },
    DeviceKey { col: 13, row: 15798, key: 0x0058cf827ff3c540 },
    DeviceKey { col: 14, row: 19234, key: 0x00bb4037442a869c },
    DeviceKey { col: 15, row: 22965, key: 0x003a83e0ddf37a6e },
];
const CPRM_KEYS: [DeviceKey; 16] = [
    DeviceKey { col: 0, row: 2057, key: 0x00d50fe4150d32d2 },
    DeviceKey { col: 1, row: 1817, key: 0x003131c69e825462 },
    DeviceKey { col: 2, row: 1032, key: 0x007c2e6878b3a494 },
    DeviceKey { col: 3, row: 1034, key: 0x003c9f93ec5848a2 },
    DeviceKey { col: 4, row: 956, key: 0x00614f4bda9876a5 },
    DeviceKey { col: 5, row: 2066, key: 0x002e901a9227fc47 },
    DeviceKey { col: 6, row: 2317, key: 0x00eebf4957d53d62 },
    DeviceKey { col: 7, row: 802, key: 0x006314ec2ca6b32b },
    DeviceKey { col: 8, row: 53, key: 0x0014f6d08c096483 },
    DeviceKey { col: 9, row: 1989, key: 0x008f7eff1d689a81 },
    DeviceKey { col: 10, row: 1690, key: 0x00ff4b538492c611 },
    DeviceKey { col: 11, row: 3032, key: 0x00909300c14c1467 },
    DeviceKey { col: 12, row: 465, key: 0x00ba5826ef832e2b },
    DeviceKey { col: 13, row: 1411, key: 0x00a92e636998767d },
    DeviceKey { col: 14, row: 744, key: 0x00313f0a51478df8 },
    DeviceKey { col: 15, row: 2300, key: 0x00d28ce525a2be4b },
];

fn rol32(code: u32, n: u32) -> u32 {
    if n == 0 {
        code
    } else {
        (code << n) | (code >> (32 - n))
    }
}

#[allow(dead_code)]
fn rol8(code: u8, n: u8) -> u8 {
    if n == 0 {
        code
    } else {
        (code << n) | (code >> (8 - n))
    }
}

// c2_init of libdvdcpxm.c: the sbox spread into a 32-bit table
#[allow(dead_code)]
fn sbox_f() -> [u32; 256] {
    let mut out = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let c0 = SBOX[i];
        let c1 = rol8(c0 ^ 0x65, 1);
        let c2 = rol8(c0 ^ 0x2b, 5);
        let c3 = rol8(c0 ^ 0xc9, 2);
        out[i] = ((c3 as u32) << 24) | ((c2 as u32) << 16) | ((c1 as u32) << 8)
            | ((c0 ^ i as u8) as u32);
        i += 1;
    }
    out
}

// the round function: add, mix in the table, mix in the rotations
fn c2_f(code: u32, key: u32) -> u32 {
    let mut work = code + key;
    work ^= SBOX_F[(work & 0xff) as usize];
    work ^= rol32(work, 9) ^ rol32(work, 22);
    work
}

// c2_g: the hash libdvdcss uses to fold a key into a key
pub(crate) fn c2_g(code: u64, key: u64) -> u64 {
    c2_enc(code, key) ^ code
}

// ten rounds over 32-bit halves; the subkeys come out of the key's bits
pub(crate) fn c2_enc(code: u64, key: u64) -> u64 {
    let mut l = ((code >> 32) & 0xffffffff) as u32;
    let mut r = (code & 0xffffffff) as u32;
    let mut ka = ((key >> 32) & 0x00ffffff) as u32;
    let mut kb = (key & 0xffffffff) as u32;
    let mut sk = [0u32; 10];
    let mut round = 0;
    while round < 10 {
        ka &= 0x00ffffff;
        sk[round] = kb + ((SBOX[((ka & 0xff) ^ round as u32) as usize] as u32) << 4);
        let kc = kb >> (32 - 17);
        let kd = ka >> (24 - 17);
        ka = (ka << 17) | kc;
        kb = (kb << 17) | kd;
        round += 1;
    }
    round = 0;
    while round < 10 {
        l += c2_f(r, sk[round]);
        let t = l;
        l = r;
        r = t;
        round += 1;
    }
    let t = l;
    l = r;
    r = t;
    ((l as u64) << 32) | (r as u64)
}

pub(crate) fn c2_dec(code: u64, key: u64) -> u64 {
    let mut l = ((code >> 32) & 0xffffffff) as u32;
    let mut r = (code & 0xffffffff) as u32;
    let mut ka = ((key >> 32) & 0x00ffffff) as u32;
    let mut kb = (key & 0xffffffff) as u32;
    let mut sk = [0u32; 10];
    let mut round = 0;
    while round < 10 {
        ka &= 0x00ffffff;
        sk[round] = kb + ((SBOX[((ka & 0xff) ^ round as u32) as usize] as u32) << 4);
        let kc = kb >> (32 - 17);
        let kd = ka >> (24 - 17);
        ka = (ka << 17) | kc;
        kb = (kb << 17) | kd;
        round += 1;
    }
    round = 9;
    loop {
        l -= c2_f(r, sk[round]);
        let t = l;
        l = r;
        r = t;
        if round == 0 {
            break;
        }
        round -= 1;
    }
    let t = l;
    l = r;
    r = t;
    ((l as u64) << 32) | (r as u64)
}

// the encrypting chain: the subkey of the next word comes out of this one
#[allow(dead_code)]
pub(crate) fn c2_ecbc(buf: &mut [u8], key: u64) {
    let mut inkey = key;
    let mut key_round = 10;
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        let inout = be64(buf, pos);
        let mut l = ((inout >> 32) & 0xffffffff) as u32;
        let mut r = (inout & 0xffffffff) as u32;
        let mut ka = ((inkey >> 32) & 0x00ffffff) as u32;
        let mut kb = (inkey & 0xffffffff) as u32;
        let mut sk = [0u32; 10];
        let mut round = 0;
        while round < key_round {
            ka &= 0x00ffffff;
            sk[round] = kb + ((SBOX[((ka & 0xff) ^ round as u32) as usize] as u32) << 4);
            let kc = kb >> (32 - 17);
            let kd = ka >> (24 - 17);
            ka = (ka << 17) | kc;
            kb = (kb << 17) | kd;
            round += 1;
        }
        round = 0;
        while round < 10 {
            l += c2_f(r, sk[round % key_round]);
            if round == 4 {
                inkey = key ^ ((r as u64 & 0x00ffffff) << 32) | (l as u64);
            }
            let t = l;
            l = r;
            r = t;
            round += 1;
        }
        let t = l;
        l = r;
        r = t;
        let out = ((l as u64) << 32) | (r as u64);
        put_be64(buf, pos, out);
        inkey &= MASK | (MASK << 32);
        pos += 8;
        key_round = 2;
    }
}

// the decrypting chain, its subkey taken at the matching round
pub(crate) fn c2_dcbc(buf: &mut [u8], key: u64) {
    let mut inkey = key;
    let mut key_round = 10;
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        let inout = be64(buf, pos);
        let mut l = ((inout >> 32) & 0xffffffff) as u32;
        let mut r = (inout & 0xffffffff) as u32;
        let mut ka = ((inkey >> 32) & 0x00ffffff) as u32;
        let mut kb = (inkey & 0xffffffff) as u32;
        let mut sk = [0u32; 10];
        let mut round = 0;
        while round < key_round {
            ka &= 0x00ffffff;
            sk[round] = kb + ((SBOX[((ka & 0xff) ^ round as u32) as usize] as u32) << 4);
            let kc = kb >> (32 - 17);
            let kd = ka >> (24 - 17);
            ka = (ka << 17) | kc;
            kb = (kb << 17) | kd;
            round += 1;
        }
        round = 9;
        loop {
            l -= c2_f(r, sk[round % key_round]);
            let t = l;
            l = r;
            r = t;
            if round == 5 {
                inkey = key ^ ((r as u64 & 0x00ffffff) << 32) | (l as u64);
            }
            if round == 0 {
                break;
            }
            round -= 1;
        }
        let t = l;
        l = r;
        r = t;
        let out = ((l as u64) << 32) | (r as u64);
        put_be64(buf, pos, out);
        pos += 8;
        key_round = 2;
    }
}

fn be64(b: &[u8], at: usize) -> u64 {
    ((b[at] as u64) << 56) | ((b[at + 1] as u64) << 48) | ((b[at + 2] as u64) << 40)
        | ((b[at + 3] as u64) << 32) | ((b[at + 4] as u64) << 24) | ((b[at + 5] as u64) << 16)
        | ((b[at + 6] as u64) << 8) | (b[at + 7] as u64)
}

fn le64(b: &[u8], at: usize) -> u64 {
    (b[at] as u64) | ((b[at + 1] as u64) << 8) | ((b[at + 2] as u64) << 16)
        | ((b[at + 3] as u64) << 24) | ((b[at + 4] as u64) << 32) | ((b[at + 5] as u64) << 40)
        | ((b[at + 6] as u64) << 48) | ((b[at + 7] as u64) << 56)
}

fn put_be64(b: &mut [u8], at: usize, v: u64) {
    let mut i = 0;
    while i < 8 {
        b[at + i] = ((v >> (56 - i * 8)) & 0xff) as u8;
        i += 1;
    }
}



#[derive(Clone, Copy)]
struct DeviceKey {
    col: u8,
    row: u16,
    key: u64,
}

// process_mkb: the records and the device keys together give the media key.
// The scan restarts from offset 16 for every key until a record's column
// matches one, so the first key with that column is the one used.
fn mkb_process(buf: &[u8], keys: &[DeviceKey]) -> (bool, u64) {
    let mut mk = 0u64;
    let mut i_dev_key = 0;
    while i_dev_key < keys.len() {
        let mut pos = 16;
        let mut no_more_records = false;
        let mut no_more_keys = false;
        let mut v_data = 0u64;
        while !no_more_records && !no_more_keys && pos < buf.len() {
            let type_ = buf[pos];
            let mut l = 0u32;
            if pos + 4 <= buf.len() {
                l = ((buf[pos + 1] as u32) << 16) | ((buf[pos + 2] as u32) << 8)
                    | (buf[pos + 3] as u32);
            }
            let mut buffer = 0u64;
            if l >= 12 {
                if pos + 12 > buf.len() {
                    break;
                }
                buffer = le64(buf, pos + 4);
            } else if l < 4 {
                l = 4;
            }
            let mut calc = false;
            if type_ == 0x82 {
                buffer = buffer.swap_bytes();
                buffer = c2_dec(buffer, mk);
                if (buffer & 0xffffffff00000000) != 0xdeadbeef00000000 {
                    pos += l as usize;
                    continue;
                }
                calc = true;
            }
            if type_ == 0x01 || calc {
                let column = (buffer >> 32) as u8;
                no_more_keys = true;
                let mut i2 = i_dev_key;
                while i2 < keys.len() {
                    if keys[i2].col == column {
                        no_more_keys = false;
                        i_dev_key = i2;
                        break;
                    }
                    i2 += 1;
                }
                if no_more_keys {
                    break;
                }
                let row = keys[i_dev_key].row;
                if 12 + row as u32 * 8 + 8 > l {
                    break;
                }
                if pos + 12 + row as usize * 8 + 8 > buf.len() {
                    break;
                }
                buffer = le64(buf, pos + 12 + row as usize * 8).swap_bytes();
                if calc {
                    buffer = c2_dec(buffer, mk);
                }
                mk = (c2_dec(buffer, keys[i_dev_key].key) & MASK)
                    ^ (((column as u64) << 32) | (row as u64));
                if (c2_dec(v_data, mk) & 0xffffffff00000000) == 0xdeadbeef00000000 {
                    return (true, mk);
                }
            } else if type_ == 0x02 {
                no_more_records = true;
            } else if type_ == 0x81 {
                v_data = buffer.swap_bytes();
            }
            pos += l as usize;
        }
        i_dev_key += 1;
    }
    (false, mk)
}

// CryptKey of css.c: the shuffle that turns the drive's replies into keys.
// The variant picks one of 32 tables; type 0 the disc's key1, 1 our key2,
// 2 the bus key. Only CPPM uses the bus key, to shuffle the disc key into
// the album id.
pub(crate) fn crypt_key(type_: u8, variant: u8, chal: &[u8; 10]) -> [u8; KEY_SIZE] {
    if type_ >= 3 || variant >= 32 {
        return [0u8; KEY_SIZE];
    }
    let mut scratch = [0u8; 10];
    let mut i = 0;
    while i < 10 {
        scratch[i] = chal[PERM_CHALLENGE[type_ as usize][i] as usize];
        i += 1;
    }
    let css_variant = if type_ == 0 { variant } else { PERM_VARIANT[(type_ - 1) as usize][variant as usize] };
    let mut tmp1 = [0u8; KEY_SIZE];
    i = 0;
    while i < KEY_SIZE {
        tmp1[i] = scratch[5 + i] ^ SECRET[i] ^ TAB2[i];
        i += 1;
    }
    let mut lfsr0 = ((tmp1[0] as u32) << 17) | ((tmp1[1] as u32) << 9)
        | (((tmp1[2] as u32) & !7u32) << 1) | 8 | ((tmp1[2] as u32) & 7);
    let mut lfsr1 = ((tmp1[3] as u32) << 9) | 0x100 | (tmp1[4] as u32);
    let mut bits = [0u8; 30];
    let mut carry = 0u32;
    let mut i_index = 30;
    loop {
        let mut i_val = 0u32;
        let mut bit = 0;
        while bit < 8 {
            let o0 = ((lfsr0 >> 24) ^ (lfsr0 >> 21) ^ (lfsr0 >> 20) ^ (lfsr0 >> 12)) & 1;
            lfsr0 = (lfsr0 << 1) | o0;
            let o1 = ((lfsr1 >> 16) ^ (lfsr1 >> 2)) & 1;
            lfsr1 = (lfsr1 << 1) | o1;
            let combined = (1 - o1) + carry + (1 - o0);
            carry = (combined >> 1) & 1;
            i_val |= (combined & 1) << bit;
            bit += 1;
        }
        i_index -= 1;
        bits[i_index] = i_val as u8;
        if i_index == 0 {
            break;
        }
    }
    let cse = VARIANTS[css_variant as usize] ^ TAB2[css_variant as usize];
    let mut tmp2 = [0u8; KEY_SIZE];
    let mut key = [0u8; KEY_SIZE];
    let mut i_term = 0u8;
    let mut i5 = 4;
    loop {
        let mut x = bits[25 + i5] ^ scratch[i5];
        x = TAB1[x as usize] ^ !TAB2[x as usize] ^ cse;
        tmp1[i5] = TAB2[x as usize] ^ TAB3[x as usize] ^ i_term;
        i_term = scratch[i5];
        if i5 == 0 {
            break;
        }
        i5 -= 1;
    }
    tmp1[4] ^= tmp1[0];
    i_term = 0;
    i5 = 4;
    loop {
        let mut x = bits[20 + i5] ^ tmp1[i5];
        x = TAB1[x as usize] ^ !TAB2[x as usize] ^ cse;
        tmp2[i5] = TAB2[x as usize] ^ TAB3[x as usize] ^ i_term;
        i_term = tmp1[i5];
        if i5 == 0 {
            break;
        }
        i5 -= 1;
    }
    tmp2[4] ^= tmp2[0];
    i_term = 0;
    i5 = 4;
    loop {
        let mut x = bits[15 + i5] ^ tmp2[i5];
        x = TAB1[x as usize] ^ !TAB2[x as usize] ^ cse;
        let y = TAB2[x as usize] ^ TAB3[x as usize] ^ i_term;
        tmp1[i5] = TAB0[y as usize] ^ TAB2[y as usize];
        i_term = tmp2[i5];
        if i5 == 0 {
            break;
        }
        i5 -= 1;
    }
    tmp1[4] ^= tmp1[0];
    i_term = 0;
    i5 = 4;
    loop {
        let mut x = bits[10 + i5] ^ tmp1[i5];
        x = TAB1[x as usize] ^ !TAB2[x as usize] ^ cse;
        let y = TAB2[x as usize] ^ TAB3[x as usize] ^ i_term;
        tmp2[i5] = TAB0[y as usize] ^ TAB2[y as usize];
        i_term = tmp1[i5];
        if i5 == 0 {
            break;
        }
        i5 -= 1;
    }
    tmp2[4] ^= tmp2[0];
    i_term = 0;
    i5 = 4;
    loop {
        let mut x = bits[5 + i5] ^ tmp2[i5];
        x = TAB1[x as usize] ^ !TAB2[x as usize] ^ cse;
        tmp1[i5] = TAB2[x as usize] ^ TAB3[x as usize] ^ i_term;
        i_term = tmp2[i5];
        if i5 == 0 {
            break;
        }
        i5 -= 1;
    }
    tmp1[4] ^= tmp1[0];
    i_term = 0;
    i5 = 4;
    loop {
        let mut x = bits[i5] ^ tmp1[i5];
        x = TAB1[x as usize] ^ !TAB2[x as usize] ^ cse;
        key[i5] = TAB2[x as usize] ^ TAB3[x as usize] ^ i_term;
        i_term = tmp1[i5];
        if i5 == 0 {
            break;
        }
        i5 -= 1;
    }
    key
}

// GetBusKey, ReadDiscKey, GetASF and process_mkb, as cpxm.c's
// cppm_set_id_album and cprm_set_id_media do them, against the CD-ROM drive
// of crate::cdrom. The disc has to be in the drive: the ids come off it.
pub(crate) fn open(mkb: &[u8], dev_path: String) -> Result<Cpxm> {
    let why = "the disc is copy protected (CPPM/CPRM): the original disc must be in a CD-ROM drive: ";
    if mkb.len() < 16 || &mkb[0..12] != b"DVDAUDIO.MKB" {
        bail!("not a DVDAUDIO.MKB: {}", dev_path);
    }
    let r = match crate::cdrom::open(dev_path) {
        Err(e) => bail!("{}{}", why, e),
        Ok(x) => x,
    };
    let agid = match r.report_agid() {
        Err(_) => {
            let mut a = 0;
            while a < 4 {
                let _ = r.invalidate_agid(a);
                a += 1;
            }
            match r.report_agid() {
                Err(e) => bail!("{}the drive will not identify the disc: {}", why, e),
                Ok(a) => a,
            }
        }
        Ok(a) => a,
    };
    let mut chal = [0u8; 10];
    let mut i = 0;
    while i < 10 {
        chal[i] = i as u8;
        i += 1;
    }
    let mut rev = [0u8; 10];
    i = 0;
    while i < 10 {
        rev[i] = chal[9 - i];
        i += 1;
    }
    match r.send_challenge(agid, &rev) {
        Err(e) => {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive refused the challenge: {}", why, e);
        }
        Ok(_) => {}
    }
    let raw1 = match r.report_key1(agid) {
        Err(e) => {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive gave no key: {}", why, e);
        }
        Ok(k) => k,
    };
    if raw1.len() < KEY_SIZE {
        let _ = r.invalidate_agid(agid);
        bail!("{}the drive's key is too short", why);
    }
    let mut key1 = [0u8; KEY_SIZE];
    i = 0;
    while i < KEY_SIZE {
        key1[i] = raw1[4 - i];
        i += 1;
    }
    let mut variant = 0u8;
    let mut found = false;
    while variant < 32 {
        if crypt_key(0, variant, &chal) == key1 {
            found = true;
            break;
        }
        variant += 1;
    }
    if !found {
        let _ = r.invalidate_agid(agid);
        bail!("{}the drive's key does not match the disc's tables", why);
    }
    let raw2 = match r.report_challenge(agid) {
        Err(e) => {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive gave no second challenge: {}", why, e);
        }
        Ok(k) => k,
    };
    if raw2.len() < 10 {
        let _ = r.invalidate_agid(agid);
        bail!("{}the drive's second challenge is too short", why);
    }
    let mut chal2 = [0u8; 10];
    i = 0;
    while i < 10 {
        chal2[i] = raw2[9 - i];
        i += 1;
    }
    let key2 = crypt_key(1, variant, &chal2);
    let mut out2 = [0u8; KEY_SIZE];
    i = 0;
    while i < KEY_SIZE {
        out2[i] = key2[4 - i];
        i += 1;
    }
    match r.send_key2(agid, &out2) {
        Err(e) => {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive refused the second key: {}", why, e);
        }
        Ok(_) => {}
    }
    let mut bus_chal = [0u8; 10];
    i = 0;
    while i < KEY_SIZE {
        bus_chal[i] = key1[i];
        bus_chal[i + KEY_SIZE] = key2[i];
        i += 1;
    }
    let bus = crypt_key(2, variant, &bus_chal);

    let cps = match r.read_copyright(0) {
        Err(e) => {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive will not report the protection: {}", why, e);
        }
        Ok(c) => c,
    };
    if cps != CPPM && cps != CPRM {
        bail!("the disc is not copy protected");
    }

    if cps == CPRM {
        // the MKB of a CPRM disc comes in 16 packs from the drive
        let mut data: Vec<u8> = Vec::new();
        let mut p = 0;
        while p < 16 {
            let pack = match r.read_cprm_mkb_pack(agid, p) {
                Err(e) => {
                    let _ = r.invalidate_agid(agid);
                    bail!("{}the drive gave no MKB pack: {}", why, e);
                }
                Ok(k) => k,
            };
            if pack.len() < CPRM_PACK {
                let _ = r.invalidate_agid(agid);
                bail!("{}the drive's MKB pack is too short", why);
            }
            if p == 0 {
                data = pack[16..CPRM_PACK].to_vec();
            } else {
                data.extend_from_slice(&pack[0..CPRM_PACK]);
            }
            p += 1;
        }
        if data.len() < CPRM_MKB_SIZE {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive's MKB is too short", why);
        }
        let rawm = match r.read_cprm_media_id(agid) {
            Err(e) => {
                let _ = r.invalidate_agid(agid);
                bail!("{}the drive gave no media id: {}", why, e);
            }
            Ok(k) => k,
        };
        if rawm.len() < 16 {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive's media id is too short", why);
        }
        let id_media = be64(&rawm[..], 0);
        let apstb = match r.report_asf(agid) {
            Err(_) => 0u64,
            Ok(a) => (a & 1) as u64,
        };
        let pair = mkb_process(&data, &CPRM_KEYS[..]);
        if !pair.0 {
            let _ = r.invalidate_agid(agid);
            bail!("{}the MKB does not match the media id", why);
        }
        let k_mu = c2_g(pair.1, id_media) & MASK;
        let k_te = be64(mkb, 0);
        return Ok(Cpxm { cps: cps, media_key: pair.1, id_album: 0, id_media: id_media,
            vr_k_t: c2_dec(k_te, k_mu) & MASK, apstb: apstb });
    }

    if r.report_asf(agid).map_or(0u8, |a| a) != 1 {
        let _ = r.invalidate_agid(agid);
        bail!("{}the drive's region does not match the disc", why);
    }
    let mut disc = match r.read_disc_key(agid) {
        Err(e) => {
            let _ = r.invalidate_agid(agid);
            bail!("{}the drive gave no disc key: {}", why, e);
        }
        Ok(k) => k,
    };
    if disc.len() < DISCKEY_SIZE {
        let _ = r.invalidate_agid(agid);
        bail!("{}the drive's disc key is too short", why);
    }
    let mut k = 0;
    while k < DISCKEY_SIZE {
        disc[k] ^= bus[KEY_SIZE - (k % KEY_SIZE) - 1];
        k += 1;
    }
    let pair = mkb_process(mkb, &CPPM_KEYS[..]);
    if !pair.0 {
        let _ = r.invalidate_agid(agid);
        bail!("{}the MKB does not match the disc", why);
    }
    Ok(Cpxm { cps: cps, media_key: pair.1, id_album: be64(&disc[..], 80),
        id_media: 0, vr_k_t: 0, apstb: 0 })
}

// true when the sector was scrambled; its last 1920 bytes are decrypted in
// place. barfoo has no use for the copy flags, so CCI is always reset and
// the scrambling control always cleared.
impl Cpxm {
// a disc with no copy protection: every block decrypts straight through
pub(crate) fn none() -> Cpxm {
    Cpxm { cps: NONE, media_key: 0, id_album: 0, id_media: 0, vr_k_t: 0, apstb: 0 }
}

pub(crate) fn decrypt(self: Cpxm, s: &mut [u8]) -> bool {
    if self.cps == CPPM {
        self.cppm_block(s)
    } else if self.cps == CPRM {
        self.cprm_block_at(self.apstb, s) != 0
    } else {
        false
    }
}
}

fn sync_code(s: &[u8]) -> bool {
    s.len() >= 4 && s[0] == 0 && s[1] == 0 && s[2] == 1 && s[3] == 0xBA
}

// the scrambling control of byte 20: the packet is scrambled when set
fn scrambled(s: &[u8]) -> bool {
    s.len() > CCI && sync_code(s) && (s[CCI] & 0x30) != 0
}

// mpeg2_reset_pes_scrambling_control
fn reset_pes(s: &mut [u8]) {
    if sync_code(s) {
        s[CCI] &= 0xCD;
    }
}

// mpeg2_reset_cci: walk the packet's PES and drop the CCI of the audio streams
fn reset_cci(s: &mut [u8]) {
    if !sync_code(s) {
        return;
    }
    let mut off = 14 + ((s[13] as usize) & 0x07);
    while off + 6 <= SECTOR {
        let pes_len = ((s[off + 4] as u32) << 8) | (s[off + 5] as u32);
        if s[off] != 0 || s[off + 1] != 0 || s[off + 2] != 1 {
            break;
        }
        if s[off + 3] == 0xBD && off + 9 <= SECTOR {
            let pcm = off + 9 + (s[off + 8] as usize);
            if pcm + 13 <= SECTOR {
                if s[pcm] == 0xA0 && s[pcm + 3] > 8 {
                    s[pcm + 12] = 0;
                } else if s[pcm] == 0xA1 && s[pcm + 3] > 4 {
                    s[pcm + 8] = 0;
                }
            }
        }
        off += 6 + (pes_len as usize);
    }
}

// is_valid_mpeg_payload: after a CPRM decrypt some stream must be there
fn payload_ok(s: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < s.len() {
        if s[i] == 0 && s[i + 1] == 0 && s[i + 2] == 1
            && (s[i + 3] == 0xB3 || s[i + 3] == 0xB8 || s[i + 3] == 0x00) {
            return true;
        }
        i += 1;
    }
    false
}

// cppm_decrypt_block: the album id starts the chain, the packet header's
// words carry it along, the subkey comes out at offset 84
impl Cpxm {
fn cppm_block(self: Cpxm, s: &mut [u8]) -> bool {
    if !scrambled(s) {
        reset_cci(s);
        return false;
    }
    let mut k = c2_g(self.id_album, self.media_key) & MASK;
    k = c2_g(be64(s, 24), k) & MASK;
    k = c2_g(be64(s, 32), k) & MASK;
    k = c2_g(be64(s, 40), k) & MASK;
    k = c2_g(be64(s, 48), k) & MASK;
    k = c2_g(be64(s, 84), k) & MASK;
    c2_dcbc(&mut s[ENC_OFF..], k);
    reset_pes(s);
    reset_cci(s);
    true
}
}


// cprm_decrypt_block: the title key plus the ASF offset keys the block; -1
// when it was scrambled but what came out is no stream, 0 when it was not.
impl Cpxm {
fn cprm_block_at(self: Cpxm, apstb: u64, s: &mut [u8]) -> i8 {
    let mut res: i8 = 0;
    if scrambled(s) {
        let k_i = self.vr_k_t + apstb;
        let k_c = c2_g(k_i, be64(s, 84)) & MASK;
        c2_dcbc(&mut s[ENC_OFF..], k_c);
        reset_pes(s);
        res = if payload_ok(s) { 1 } else { -1 };
    }
    reset_cci(s);
    res
}
}


// dvdcpxm_decrypt: with no scrambling the block answers directly; otherwise
// the retained offset is tried on a copy and, when it is wrong, every other
// byte until a decryption leaves a stream behind: the drive's ASF answer
// is often wrong for CPRM.
impl Cpxm {
#[allow(dead_code)]
fn cprm_guess(self: Cpxm, s: &mut [u8]) -> (bool, u64) {
    if !scrambled(s) {
        return (self.cprm_block_at( self.apstb, s) != 0, self.apstb)
    }
    let mut copy = s.to_vec();
    let r = self.cprm_block_at( self.apstb, &mut copy);
    if r == 1 {
        let mut i = 0;
        while i < s.len() {
            s[i] = copy[i];
            i += 1;
        }
        return (true, self.apstb)
    }
    let mut guess = 0;
    while guess < 256 {
        if guess as u64 != self.apstb {
            let mut copy2 = s.to_vec();
            if self.cprm_block_at( guess as u64, &mut copy2) == 1 {
                let mut i = 0;
                while i < s.len() {
                    s[i] = copy2[i];
                    i += 1;
                }
                return (true, guess as u64)
            }
        }
        guess += 1;
    }
    (false, self.apstb)
}
}


// the offset that works on a scrambled block, for a caller that wants to
// keep it instead of re-guessing per block
impl Cpxm {
#[allow(dead_code)]
pub(crate) fn fix_apstb(self: Cpxm, s: &[u8]) -> Cpxm {
    if self.cps != CPRM || !scrambled(s) {
        return self;
    }
    let mut copy = s.to_vec();
    if self.cprm_block_at( self.apstb, &mut copy) == 1 {
        return self;
    }
    let mut guess = 0;
    while guess < 256 {
        if guess as u64 != self.apstb {
            let mut copy2 = s.to_vec();
            if self.cprm_block_at( guess as u64, &mut copy2) == 1 {
                let mut out = self;
                out.apstb = guess as u64;
                return out;
            }
        }
        guess += 1;
    }
    self
}
}

