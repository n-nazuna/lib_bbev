use crate::blk_cmd::{XferDirection, XferLength, XferParameter};
use crate::scsi::{Command, Response, SenseData, Status};
use io_uring::{opcode, squeue, types};
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

pub struct Device {
    raw_fd: OwnedFd,
    sector_size_bytes: u32,
    max_transfer_bytes: usize,
}

#[derive(Debug)]
pub struct SgIoError {
    pub kind: SgIoErrorKind,
}

#[derive(Debug)]
pub enum SgIoErrorKind {
    UringCmdFailed(io::Error),
    InvalidTransferLength,
    TransferTooLarge {
        requested: usize,
        maximum: usize,
    },
    TransferLengthMismatch {
        expected: usize,
        actual: usize,
    },
    UnexpectedResidual {
        requested: u32,
        residual: i32,
    },
    TransportError {
        status: u8,
        host_status: u8,
        driver_status: u8,
        sense: Vec<u8>,
    },
}

impl fmt::Display for SgIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            SgIoErrorKind::UringCmdFailed(error) => {
                write!(f, "io_uring bsg command failed: {error}")
            }
            SgIoErrorKind::InvalidTransferLength => write!(f, "invalid transfer length"),
            SgIoErrorKind::TransferTooLarge { requested, maximum } => {
                write!(
                    f,
                    "transfer too large: requested={requested} bytes, maximum={maximum} bytes"
                )
            }
            SgIoErrorKind::TransferLengthMismatch { expected, actual } => {
                write!(
                    f,
                    "transfer length mismatch: expected={expected} bytes, actual={actual} bytes"
                )
            }
            SgIoErrorKind::UnexpectedResidual {
                requested,
                residual,
            } => {
                write!(
                    f,
                    "incomplete or invalid transfer: requested={requested} bytes, residual={residual} bytes"
                )
            }
            SgIoErrorKind::TransportError {
                status,
                host_status,
                driver_status,
                sense,
            } => {
                write!(
                    f,
                    "SG_IO transport failed: status=0x{status:02X}, host_status=0x{host_status:02X}, \
                     driver_status=0x{driver_status:02X}, sense={sense:02X?}"
                )
            }
        }
    }
}

impl std::error::Error for SgIoError {}

const BSG_PROTOCOL_SCSI: u32 = 0;
const BSG_SUB_PROTOCOL_SCSI_CMD: u32 = 0;
const DEFAULT_TIMEOUT_MILLIS: u32 = 1_200_000_000;
// bsg reports DRIVER_SENSE for CHECK CONDITION even when transport succeeded.
const DRIVER_SENSE: u8 = 0x08;

/// `struct bsg_uring_cmd` (linux/bsg.h): the 80-byte payload of an SQE128
/// `IORING_OP_URING_CMD` sent to a bsg device.
#[repr(C)]
struct BsgUringCmd {
    request: u64,
    request_len: u32,
    protocol: u32,
    subprotocol: u32,
    max_response_len: u32,
    response: u64,
    dout_xferp: u64,
    dout_xfer_len: u32,
    dout_iovec_count: u32,
    din_xferp: u64,
    din_xfer_len: u32,
    din_iovec_count: u32,
    timeout_ms: u32,
    reserved: [u8; 12],
}

const _: () = assert!(std::mem::size_of::<BsgUringCmd>() == 80);

impl BsgUringCmd {
    fn into_bytes(self) -> [u8; 80] {
        // SAFETY: repr(C), 80 bytes (asserted above), integers only and no padding.
        unsafe { std::mem::transmute(self) }
    }
}

/// Interprets a bsg `IORING_OP_URING_CMD` completion.
///
/// `result` and `res2` are the CQE `result` and `res2` (layout: `bsg_scsi_res2_*`
/// in linux/bsg.h). `requested` is the data transfer length in bytes and
/// `sense` the buffer given to `build_entry`.
pub fn check_completion(
    result: i32,
    res2: u64,
    requested: u32,
    sense: &[u8],
) -> Result<Response, SgIoError> {
    if result < 0 {
        return Err(SgIoError {
            kind: SgIoErrorKind::UringCmdFailed(io::Error::from_raw_os_error(-result)),
        });
    }

    let device_status = res2 as u8;
    let driver_status = (res2 >> 8) as u8;
    let host_status = (res2 >> 16) as u8;
    let sense_len = usize::from((res2 >> 24) as u8).min(sense.len());
    let resid = (res2 >> 32) as u32;
    let sense = &sense[..sense_len];

    if host_status != 0
        || (driver_status != 0 && !(device_status == 0x02 && driver_status == DRIVER_SENSE))
    {
        return Err(SgIoError {
            kind: SgIoErrorKind::TransportError {
                status: device_status,
                host_status,
                driver_status,
                sense: sense.to_vec(),
            },
        });
    }

    // A successful command must transfer the whole buffer. A failed command
    // may transfer only part of it; return its SCSI status and sense to the caller.
    if resid > requested || (device_status == 0 && resid != 0) {
        return Err(SgIoError {
            kind: SgIoErrorKind::UnexpectedResidual {
                requested,
                residual: i32::try_from(resid).unwrap_or(i32::MAX),
            },
        });
    }

    Ok(Response {
        status: match device_status {
            0x00 => Status::Good,
            0x02 => Status::CheckCondition,
            0x08 => Status::Busy,
            0x18 => Status::ReservationConflict,
            status => Status::Other(status),
        },
        sense_data: SenseData::from_bytes(sense),
    })
}

impl Device {
    pub fn new(raw_fd: OwnedFd, sector_size_bytes: u32, max_transfer_bytes: usize) -> Self {
        Self {
            raw_fd,
            sector_size_bytes,
            max_transfer_bytes,
        }
    }

    fn transfer_len_bytes(&self, xfer: XferParameter) -> Result<usize, SgIoError> {
        let length = match xfer {
            XferParameter::XferDirection(XferDirection::TargetToInitiator(length))
            | XferParameter::XferDirection(XferDirection::InitiatorToTarget(length)) => {
                if matches!(
                    length,
                    XferLength::Sectors(0) | XferLength::Pages(0) | XferLength::Bytes(0)
                ) {
                    return Err(SgIoError {
                        kind: SgIoErrorKind::InvalidTransferLength,
                    });
                }
                length
            }
            XferParameter::NoDataTransfer => return Ok(0),
        };

        let requested = match length {
            XferLength::Sectors(sectors) => usize::try_from(sectors)
                .ok()
                .and_then(|sectors| sectors.checked_mul(self.sector_size_bytes as usize)),
            XferLength::Pages(pages) => usize::try_from(pages)
                .ok()
                .and_then(|pages| pages.checked_mul(512)),
            XferLength::Bytes(bytes) => Some(bytes),
        }
        .ok_or(SgIoError {
            kind: SgIoErrorKind::InvalidTransferLength,
        })?;

        let maximum = self.max_transfer_bytes;

        if requested > maximum {
            return Err(SgIoError {
                kind: SgIoErrorKind::TransferTooLarge { requested, maximum },
            });
        }

        Ok(requested)
    }

    pub fn allocate(&self, cmd: &Command) -> Result<Vec<u8>, SgIoError> {
        Ok(vec![0; self.transfer_len_bytes(cmd.xfer)?])
    }

    /// Builds the SQE128 `IORING_OP_URING_CMD` for a bsg device.
    ///
    /// The entry has `IOSQE_ASYNC` set. Without it io_uring first issues the
    /// command non-blocking, where bsg maps the data buffer with `GFP_NOWAIT`
    /// and fails with `ENOMEM` (not `EAGAIN`, so there is no retry).
    ///
    /// `cmd`, `buf` and `sense` are referenced by address, so they must stay
    /// alive and unmoved until the completion is reaped. The result is
    /// reported in the CQE `res2` (see `bsg_scsi_res2_*` in linux/bsg.h), and
    /// the sense data is written to `sense`.
    pub fn build_entry(
        &self,
        cmd: &Command,
        buf: &mut [u8],
        sense: &mut [u8],
    ) -> Result<squeue::Entry128, SgIoError> {
        let cdb_slice = cmd.cdb.as_bytes();
        let xfer = cmd.xfer;
        let expected_len = self.transfer_len_bytes(xfer)?;

        if buf.len() != expected_len {
            return Err(SgIoError {
                kind: SgIoErrorKind::TransferLengthMismatch {
                    expected: expected_len,
                    actual: buf.len(),
                },
            });
        }

        let dxfer_len = u32::try_from(buf.len()).map_err(|_| SgIoError {
            kind: SgIoErrorKind::InvalidTransferLength,
        })?;

        let (dout_xfer_len, dout_xferp, din_xfer_len, din_xferp) = match xfer {
            XferParameter::XferDirection(XferDirection::TargetToInitiator(_)) => {
                (0, 0, dxfer_len, buf.as_mut_ptr() as u64)
            }
            XferParameter::XferDirection(XferDirection::InitiatorToTarget(_)) => {
                (dxfer_len, buf.as_mut_ptr() as u64, 0, 0)
            }
            XferParameter::NoDataTransfer => (0, 0, 0, 0),
        };

        let bsg_cmd = BsgUringCmd {
            request: cdb_slice.as_ptr() as u64,
            request_len: cdb_slice.len() as u32,
            protocol: BSG_PROTOCOL_SCSI,
            subprotocol: BSG_SUB_PROTOCOL_SCSI_CMD,
            max_response_len: sense.len() as u32,
            response: sense.as_mut_ptr() as u64,
            dout_xferp,
            dout_xfer_len,
            dout_iovec_count: 0,
            din_xferp,
            din_xfer_len,
            din_iovec_count: 0,
            timeout_ms: DEFAULT_TIMEOUT_MILLIS,
            reserved: [0; 12],
        };

        // bsg ignores cmd_op; everything is in the 80-byte payload.
        Ok(
            opcode::UringCmd80::new(types::Fd(self.raw_fd.as_raw_fd()), 0)
                .cmd(bsg_cmd.into_bytes())
                .build()
                .flags(squeue::Flags::ASYNC),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{DRIVER_SENSE, SgIoErrorKind, check_completion};
    use crate::scsi::Status;

    // bsg_scsi_res2_build() in linux/bsg.h
    fn res2(device: u8, driver: u8, host: u8, sense_len: u8, resid: u32) -> u64 {
        (u64::from(resid) << 32)
            | (u64::from(sense_len) << 24)
            | (u64::from(host) << 16)
            | (u64::from(driver) << 8)
            | u64::from(device)
    }

    // 入力: GOOD / BUSY / RESERVATION CONFLICT / 未定義status、残量なし。
    // 期待値: いずれもOk(Response)、statusを保持、senseなし。
    #[test]
    fn command_status_is_returned_as_a_response() {
        for (status, expected) in [
            (0x00, Status::Good),
            (0x08, Status::Busy),
            (0x18, Status::ReservationConflict),
            (0x28, Status::Other(0x28)),
        ] {
            let response = check_completion(0, res2(status, 0, 0, 0, 0), 512, &[0; 32]).unwrap();
            assert_eq!(response.status, expected, "SCSI STATUS");
            assert!(response.sense_data.is_none(), "SENSE DATA");
        }
    }

    // 入力: CHECK CONDITION、DRIVER_SENSE、残量512、22バイトのATA descriptor sense。
    // 期待値: 送信エラーにせずResponseを返し、SAT経由でSTATUS=51/ERROR=04を取得。
    #[test]
    fn check_condition_with_driver_sense_reaches_sat() {
        let sense = [
            0x72, 0x0b, 0, 0, 0, 0, 0, 14, 0x09, 0x0c, 1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x51,
        ];
        let response =
            check_completion(0, res2(0x02, DRIVER_SENSE, 0, 22, 512), 512, &sense).unwrap();
        assert_eq!(response.status, Status::CheckCondition, "SCSI STATUS");
        let sat = crate::scsi::sat::AtaPt::new(crate::ata::Command::builder().nondata());
        let ata = sat.response(&response).unwrap();
        assert_eq!(ata.status, 0x51, "ATA STATUS");
        assert_eq!(ata.error, 0x04, "ATA ERROR");
    }

    // 入力: 実バッファにはATA descriptorがあるが、sense長=8（senseヘッダのみ）。
    // 期待値: descriptor本体を読まず、SAT変換結果はNone。
    #[test]
    fn only_written_sense_bytes_are_parsed() {
        let sense = [
            0x72, 0x0b, 0, 0, 0, 0, 0, 14, 0x09, 0x0c, 1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x51,
        ];
        let response = check_completion(0, res2(0x02, DRIVER_SENSE, 0, 8, 0), 512, &sense).unwrap();
        let sat = crate::scsi::sat::AtaPt::new(crate::ata::Command::builder().nondata());
        assert!(sat.response(&response).is_none());
    }

    // 入力: hostエラー、またはDRIVER_SENSE以外のdriverエラー。
    // 期待値: transport失敗としてErr。
    #[test]
    fn host_and_driver_failures_remain_errors() {
        for res2 in [res2(0x02, 0, 1, 0, 0), res2(0x02, 4, 0, 0, 0)] {
            assert!(matches!(
                check_completion(0, res2, 512, &[]),
                Err(error) if matches!(error.kind, SgIoErrorKind::TransportError { .. })
            ));
        }
    }

    // 入力: CQEのresultが負のerrno。
    // 期待値: UringCmdFailedとしてErr。
    #[test]
    fn negative_cqe_result_is_an_error() {
        assert!(matches!(
            check_completion(-libc::EINVAL, 0, 512, &[]),
            Err(error) if matches!(error.kind, SgIoErrorKind::UringCmdFailed(_))
        ));
    }

    // 入力: GOODだが残量が1、またはCHECK CONDITIONで残量が要求長512を超える513。
    // 期待値: UnexpectedResidualを返す。
    #[test]
    fn invalid_residuals_are_rejected() {
        for res2 in [res2(0, 0, 0, 0, 1), res2(0x02, DRIVER_SENSE, 0, 0, 513)] {
            assert!(matches!(
                check_completion(0, res2, 512, &[]),
                Err(error) if matches!(error.kind, SgIoErrorKind::UnexpectedResidual { .. })
            ));
        }
    }
}
