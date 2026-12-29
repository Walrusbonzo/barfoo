//! The CD-ROM drive side of DVD-Audio's copy protection: the ioctls the drive
//! answers with the ids every CPS key derives from, after libdvdcss's ioctl.c.
//!
//! The drive state is per open file, and the kernel's own DVD_AUTH ioctl (0x5392)
//! refuses an authentication that was not asked for by the one holding the drive
//! open, so every CPS key sequence opens the drive itself and closes it when
//! done. Nothing is cached between sequences: an AGID is asked for each time
//! and the four it can carry are all invalidated first, as libdvdcss does.
//!
//! DVD_READ_STRUCT (0x5390) takes the kernel's `union dvd_struct` (2058 bytes:
//! the type and one byte of it at 0 and 1, every member's payload at 2), and
//! DVD_AUTH the 16-byte `union dvd_authinfo` (type at 0, then the 2-bit
//! `agid` bitfield that gcc puts at byte 1; the challenge, the keys and the
//! MKB answer follow at 2, the ASF flag is the third bit of byte 1). Both
//! are sent both ways.
//!
//! CPRM's MKB and media id do not go through those ioctls: they come as raw
//! SCSI through SG_IO (0x2285) with the READ_DVD_STRUCTURE command byte
//! (0xAD from linux/cdrom.h), the CPRM variant of libdvdcss.
//!
//! Only Linux gets real code; the stubs keep the rest compiling, and every
//! CPS disc then fails with "the original disc must be in a CD-ROM drive"
//! from cpxm::open.

#[cfg(target_os = "linux")]
mod drive {
    use anyhow::{bail, Result};
    use libc::{c_char, c_int};
    use std::mem::zeroed;

    extern "C" {
        #[link_name = "__errno_location"]
        fn errno_loc() -> *mut c_int;
    }

    fn errno() -> c_int {
        unsafe { *errno_loc() }
    }

    // the ioctls of linux/cdrom.h
    const DVD_READ_STRUCT: u64 = 0x5390;
    const DVD_AUTH: u64 = 0x5392;
    const DVD_STRUCT_PHYSICAL: u8 = 0x00;
    const DVD_STRUCT_COPYRIGHT: u8 = 0x01;
    const DVD_STRUCT_DISCKEY: u8 = 0x02;
    const DVD_LU_SEND_CHALLENGE: u8 = 3;
    const DVD_LU_SEND_KEY: u8 = 4;
    const DVD_LU_SEND_TITLE_KEY: u8 = 5;
    const DVD_LU_SEND_ASF: u8 = 6;
    const DVD_INVALIDATE_AGID: u8 = 9;
    const DVD_CHALLENGE_SIZE: usize = 10;
    const KEY_SIZE: usize = 5;
    const DISCKEY_SIZE: usize = 2048;

    // CPRM's raw SCSI, as in libdvdcss's CPRM variant
    const SG_IO: u64 = 0x2285;
    const SG_DXFER_FROM_DEV: c_int = -3;
    const READ_DVD_STRUCTURE: u8 = 0xAD;
    const CPRM_MEDIA_ID: u8 = 20;
    const CPRM_MKB: u8 = 36;
    const CPRM_MEDIA_ID_SIZE: usize = 20;
    const CPRM_PACK: usize = 24576;
    const CPRM_EXTRA_SIZE: usize = 4;
    const CPRM_SENSE_SIZE: usize = 128;

    #[repr(C)]
    struct DvdStruct {
        type_: u8,
        one: u8,
        payload: [u8; 2056],
    }

    #[repr(C)]
    struct DvdAuthInfo {
        type_: u8,
        one: u8,
        payload: [u8; 14],
    }

    // the kernel's sg_io_hdr, as in scsi/sg.h
    #[repr(C)]
    struct SgIoHdr {
        interface_id: c_int,
        dxfer_direction: c_int,
        cmd_len: u8,
        mx_sb_len: u8,
        iovec_count: u16,
        dxfer_len: u32,
        dxferp: *mut c_char,
        cmdp: *mut c_char,
        sbp: *mut c_char,
        timeout: u32,
        flags: u32,
        pack_id: c_int,
        usr_ptr: *mut c_char,
        status: u8,
        masked_status: u8,
        msg_status: u8,
        sb_len_wr: u8,
        host_status: u16,
        driver_status: u16,
        resid: c_int,
        duration: u32,
        info: u32,
    }

    extern "C" {
        fn ioctl(fd: c_int, request: u64, ...) -> c_int;
    }

    pub struct Cdrom {
        fd: c_int,
    }

    impl Drop for Cdrom {
        fn drop(&mut self) {
            unsafe { libc::close(self.fd) };
        }
    }

    // the given path, then the well-known names
    pub fn open(path: String) -> Result<Cdrom> {
        let names = [
            path.clone(),
            "/dev/cdrom".to_string(),
            "/dev/sr0".to_string(),
            "/dev/dvd".to_string(),
        ];
        for name in names {
            if name.is_empty() {
                continue;
            }
            let mut p = name.into_bytes();
            p.push(0);
            let fd = unsafe { libc::open(p.as_ptr() as *const c_char, libc::O_RDONLY) };
            if fd >= 0 {
                return Ok(Cdrom { fd });
            }
        }
        bail!(
            "{} is not a CD-ROM drive, and neither is /dev/cdrom nor /dev/sr0",
            path
        );
    }

    impl Cdrom {
        // the drive's raw SCSI read: one command, `want` bytes back
        fn sg_read(self: &Cdrom, want: usize, cdb: &[u8; 12]) -> Result<Vec<u8>> {
            let mut data: Vec<u8> = vec![0; CPRM_EXTRA_SIZE + CPRM_PACK];
            let mut sense: Vec<u8> = vec![0; CPRM_SENSE_SIZE];
            let mut hdr: SgIoHdr = unsafe { zeroed() };
            hdr.interface_id = b'S' as c_int;
            hdr.dxfer_direction = SG_DXFER_FROM_DEV;
            hdr.cmd_len = 12;
            hdr.cmdp = cdb.as_ptr() as *mut c_char;
            hdr.dxfer_len = want as u32;
            hdr.dxferp = data.as_mut_ptr() as *mut c_char;
            hdr.mx_sb_len = CPRM_SENSE_SIZE as u8;
            hdr.sbp = sense.as_mut_ptr() as *mut c_char;
            hdr.timeout = 10000;
            let r = unsafe { ioctl(self.fd, SG_IO, &mut hdr as *mut SgIoHdr) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            if hdr.status != 0 || hdr.host_status != 0 || hdr.driver_status != 0 {
                bail!("failed: SCSI status {:#04x}, host {:#04x}, driver {:#04x}",
                    hdr.status, hdr.host_status, hdr.driver_status);
            }
            // resid is what the drive did not transfer
            let mut got = want as i64 - hdr.resid as i64;
            if got < 0 || got > want as i64 {
                got = want as i64;
            }
            Ok(data[CPRM_EXTRA_SIZE..CPRM_EXTRA_SIZE + got as usize].to_vec())
        }

        // 0x22: the disc's AGID; the drive keeps four of them free
        pub fn report_agid(self: &Cdrom) -> Result<i32> {
            let mut ans: DvdStruct = unsafe { zeroed() };
            ans.type_ = DVD_STRUCT_PHYSICAL;
            ans.one = 0;
            let r = unsafe { ioctl(self.fd, DVD_READ_STRUCT, &mut ans as *mut DvdStruct) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(ans.one as i32)
        }

        // 0x39: the drive forgets the AGID's keys, so none of a stale one leaks
        pub fn invalidate_agid(self: &Cdrom, agid: i32) -> Result<()> {
            let mut ans: DvdAuthInfo = unsafe { zeroed() };
            ans.type_ = DVD_INVALIDATE_AGID;
            ans.one = ((agid as u8) << 2) & 3;
            let r = unsafe { ioctl(self.fd, DVD_AUTH, &mut ans as *mut DvdAuthInfo) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(())
        }

        // 0x33: the disc's key for the challenge the caller sends
        pub fn send_challenge(self: &Cdrom, agid: i32, chal: &[u8; DVD_CHALLENGE_SIZE]) -> Result<()> {
            let mut ans: DvdAuthInfo = unsafe { zeroed() };
            ans.type_ = DVD_LU_SEND_CHALLENGE;
            ans.one = (agid as u8) & 3;
            for i in 0..DVD_CHALLENGE_SIZE {
                ans.payload[i] = chal[i];
            }
            let r = unsafe { ioctl(self.fd, DVD_AUTH, &mut ans as *mut DvdAuthInfo) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(())
        }

        // 0x34: what the drive answers to a challenge it was sent
        pub fn report_key1(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            let mut ans: DvdAuthInfo = unsafe { zeroed() };
            ans.type_ = DVD_LU_SEND_KEY;
            ans.one = (agid as u8) & 3;
            let r = unsafe { ioctl(self.fd, DVD_AUTH, &mut ans as *mut DvdAuthInfo) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(ans.payload[0..KEY_SIZE].to_vec())
        }

        // 0x36: the drive's second challenge, for the second bus key
        pub fn report_challenge(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            let mut ans: DvdAuthInfo = unsafe { zeroed() };
            ans.type_ = DVD_LU_SEND_CHALLENGE;
            ans.one = (agid as u8) & 3;
            let r = unsafe { ioctl(self.fd, DVD_AUTH, &mut ans as *mut DvdAuthInfo) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(ans.payload[0..DVD_CHALLENGE_SIZE].to_vec())
        }

        // 0x35: the second key; the answer says which region the disc is for
        pub fn send_key2(self: &Cdrom, agid: i32, key: &[u8; KEY_SIZE]) -> Result<()> {
            let mut ans: DvdAuthInfo = unsafe { zeroed() };
            ans.type_ = DVD_LU_SEND_TITLE_KEY;
            ans.one = (agid as u8) & 3;
            for i in 0..KEY_SIZE {
                ans.payload[i] = key[i];
            }
            ans.payload[6] = 1;
            let r = unsafe { ioctl(self.fd, DVD_AUTH, &mut ans as *mut DvdAuthInfo) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(())
        }

        // the disc's copyright flags, cpst: 1 for CPPM, 2 for CPRM
        pub fn read_copyright(self: &Cdrom, layer: i32) -> Result<u8> {
            let mut ans: DvdStruct = unsafe { zeroed() };
            ans.type_ = DVD_STRUCT_COPYRIGHT;
            ans.one = (layer as u8) & 1;
            let r = unsafe { ioctl(self.fd, DVD_READ_STRUCT, &mut ans as *mut DvdStruct) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(ans.payload[0])
        }

        // the 2048-byte disc key, shuffled by the bus key in cpxm
        pub fn read_disc_key(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            let mut ans: DvdStruct = unsafe { zeroed() };
            ans.type_ = DVD_STRUCT_DISCKEY;
            ans.one = (agid as u8) & 1;
            let r = unsafe { ioctl(self.fd, DVD_READ_STRUCT, &mut ans as *mut DvdStruct) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok(ans.payload[0..DISCKEY_SIZE].to_vec())
        }

        // whether the drive is in the region the disc was pressed for
        pub fn report_asf(self: &Cdrom, agid: i32) -> Result<u8> {
            let mut ans: DvdAuthInfo = unsafe { zeroed() };
            ans.type_ = DVD_LU_SEND_ASF;
            ans.one = ((agid as u8) & 3) | (1 << 2);
            let r = unsafe { ioctl(self.fd, DVD_AUTH, &mut ans as *mut DvdAuthInfo) };
            if r < 0 {
                let e = errno();
                bail!("failed: errno {}", e);
            }
            Ok((ans.one >> 2) & 1)
        }

        // CPRM: the 20-byte media id, SCSI command 20
        pub fn read_cprm_media_id(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            let mut cdb: [u8; 12] = [0; 12];
            cdb[0] = READ_DVD_STRUCTURE;
            cdb[2] = CPRM_MEDIA_ID;
            cdb[4] = (agid as u8) & 1;
            cdb[6] = CPRM_EXTRA_SIZE as u8;
            cdb[8] = ((CPRM_MEDIA_ID_SIZE + CPRM_EXTRA_SIZE) >> 8) as u8;
            cdb[9] = (CPRM_MEDIA_ID_SIZE + CPRM_EXTRA_SIZE) as u8;
            cdb[10] = (((agid as u8) << 6) & 0xc0) as u8;
            cdb[11] = CPRM_SENSE_SIZE as u8;
            let v = self.sg_read(CPRM_MEDIA_ID_SIZE + 2 * CPRM_EXTRA_SIZE, &cdb)?;
            Ok(v[CPRM_EXTRA_SIZE..CPRM_EXTRA_SIZE + CPRM_MEDIA_ID_SIZE].to_vec())
        }

        // the MKB of a CPRM disc comes in 16 packs, SCSI command 36
        #[allow(dead_code)]
        pub fn read_cprm_mkb_total(self: &Cdrom, agid: i32) -> Result<u8> {
            let mut cdb: [u8; 12] = [0; 12];
            cdb[0] = READ_DVD_STRUCTURE;
            cdb[2] = CPRM_MKB;
            cdb[4] = (agid as u8) & 1;
            cdb[6] = CPRM_EXTRA_SIZE as u8;
            cdb[8] = 1;
            cdb[9] = 1;
            cdb[10] = (((agid as u8) << 6) & 0xc0) as u8;
            cdb[11] = CPRM_SENSE_SIZE as u8;
            let one = self.sg_read(1, &cdb)?;
            if one.is_empty() {
                bail!("no MKB total from the drive");
            }
            Ok(one[0])
        }

        pub fn read_cprm_mkb_pack(self: &Cdrom, agid: i32, pack: i32) -> Result<Vec<u8>> {
            let mut cdb: [u8; 12] = [0; 12];
            cdb[0] = READ_DVD_STRUCTURE;
            cdb[2] = CPRM_MKB;
            cdb[4] = (agid as u8) & 1;
            cdb[6] = CPRM_EXTRA_SIZE as u8;
            cdb[8] = ((CPRM_PACK + CPRM_EXTRA_SIZE) >> 8) as u8;
            cdb[9] = (CPRM_PACK + CPRM_EXTRA_SIZE) as u8;
            cdb[10] = ((((pack as u8) << 6) & 0xff) | (((agid as u8) << 6) & 0xc0)) as u8;
            cdb[11] = CPRM_SENSE_SIZE as u8;
            let v = self.sg_read(CPRM_PACK, &cdb)?;
            if v.len() < CPRM_PACK {
                bail!("short MKB pack: {} of {} bytes", v.len(), CPRM_PACK);
            }
            Ok(v)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn kernel_layout() {
            // the payloads and the flag byte where the kernel has them
            let b: DvdStruct = unsafe { zeroed() };
            let p = &b.type_ as *const u8 as usize;
            let o = &b.one as *const u8 as usize;
            let q = &b.payload as *const u8 as usize;
            assert!(o - p == 1);
            assert!(q - p == 2);
            assert!(std::mem::size_of::<DvdStruct>() == 2058);
            let c: DvdAuthInfo = unsafe { zeroed() };
            let p = &c.type_ as *const u8 as usize;
            let o = &c.one as *const u8 as usize;
            let q = &c.payload as *const u8 as usize;
            assert!(o - p == 1);
            assert!(q - o == 1);
            assert!(std::mem::size_of::<DvdAuthInfo>() == 16);
        }

        #[test]
        fn a_drive_that_is_not_one() -> Result<()> {
            // /dev/null opens, and every ioctl there fails with an errno
            let d = crate::cdrom::open("/dev/null".to_string())?;
            assert!(d.report_agid().is_err());
            assert!(d.read_copyright(0).is_err());
            assert!(d.report_asf(0).is_err());
            assert!(d.read_disc_key(0).is_err());
            assert!(d.read_cprm_media_id(0).is_err());
            assert!(d.read_cprm_mkb_pack(0, 0).is_err());
            Ok(())
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod drive {
    use anyhow::{bail, Result};

    const DVD_CHALLENGE_SIZE: usize = 10;
    const KEY_SIZE: usize = 5;

    pub struct Cdrom {}

    pub fn open(path: String) -> Result<Cdrom> {
        bail!("no CD-ROM ioctls off Linux: {}", path);
    }

    impl Cdrom {
        pub fn report_agid(self: &Cdrom) -> Result<i32> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn invalidate_agid(self: &Cdrom, agid: i32) -> Result<()> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn send_challenge(self: &Cdrom, agid: i32, chal: &[u8; DVD_CHALLENGE_SIZE]) -> Result<()> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn report_key1(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn report_challenge(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn send_key2(self: &Cdrom, agid: i32, key: &[u8; KEY_SIZE]) -> Result<()> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn read_copyright(self: &Cdrom, layer: i32) -> Result<u8> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn read_disc_key(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn report_asf(self: &Cdrom, agid: i32) -> Result<u8> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn read_cprm_media_id(self: &Cdrom, agid: i32) -> Result<Vec<u8>> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn read_cprm_mkb_total(self: &Cdrom, agid: i32) -> Result<u8> {
            bail!("no CD-ROM ioctls off Linux")
        }
        pub fn read_cprm_mkb_pack(self: &Cdrom, agid: i32, pack: i32) -> Result<Vec<u8>> {
            bail!("no CD-ROM ioctls off Linux")
        }
    }
}

pub(crate) use drive::*;