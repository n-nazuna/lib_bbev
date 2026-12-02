//! io_uring (bsg uring_cmd) 経由の READ DMA EXT のサンプル。
//!
//! bsg デバイス (/dev/bsg/*) と、bsg の uring_cmd に対応したカーネルが必要。
//!
//! 使用例: cargo run --example io_uring -- /dev/bsg/0:0:0:0

use io_uring::{IoUring, cqueue, squeue};
use lib_bbev::ata::{Command, CommandCode};
use lib_bbev::blk_cmd::XferLength;
use lib_bbev::engine::io_uring_cmd::{Device, check_completion};
use lib_bbev::scsi::Status;
use lib_bbev::scsi::sat::AtaPt;
use std::env;
use std::error::Error;
use std::fs::OpenOptions;
use std::os::fd::OwnedFd;

fn main() -> Result<(), Box<dyn Error>> {
    let device_path = env::args()
        .nth(1)
        .ok_or("usage: cargo run --example io_uring -- <bsg_device_path>")?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(device_path)?;
    let device = Device::new(OwnedFd::from(file), 512, 128 * 1024);

    // bsg の uring_cmd は SQE128 / CQE32 が必須。
    let mut ring = IoUring::<squeue::Entry128, cqueue::Entry32>::builder().build(8)?;

    let ata = Command::builder()
        .lba(0)
        .count(1)
        .command(CommandCode::ReadDmaExt)
        .dma_data_in(XferLength::Sectors(1));
    let scsi = AtaPt::new(ata).cdb16();
    let mut buffer = device.allocate(&scsi)?;
    let mut sense = [0u8; 32];
    let entry = device.build_entry(&scsi, &mut buffer, &mut sense)?;

    // SAFETY: the entry points into `scsi`, `buffer` and `sense`, which stay
    // alive and unmoved until the completion is reaped below.
    unsafe { ring.submission().push(&entry)? };
    ring.submit_and_wait(1)?;
    let cqe = ring
        .completion()
        .next()
        .ok_or("no completion queue entry")?;

    // res2 は CQE32 の big_cqe[0]。
    let response = check_completion(cqe.result(), cqe.big_cqe()[0], buffer.len() as u32, &sense)?;

    if response.status != Status::Good {
        return Err(format!("READ DMA EXT failed: {response:?}").into());
    }

    print!("First 16 bytes:");
    for byte in buffer.iter().take(16) {
        print!(" {byte:02X}");
    }
    println!();
    Ok(())
}
