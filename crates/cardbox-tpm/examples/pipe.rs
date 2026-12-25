//! A TPM on standard input and output, for the "cmd" transport of
//! tpm2-tss: `tpm2_getrandom -T "cmd:pipe tpm.bin" 8`.
//!
//! The state is also kept in `<file>.state` from one run to the next,
//! since every tool starts its own process. Objects left by the previous
//! one are flushed, as the resource manager of an operating system does.

use std::io::{Read, Write};

fn main() -> std::io::Result<()> {
    let file = std::env::args().nth(1).expect("usage: pipe FILE");
    let state = format!("{file}.state");
    let mut tpm = cardbox_tpm::Tpm::new(Some(file.into()))?;
    if let Ok(s) = std::fs::read(&state) {
        tpm.load(&s).map_err(std::io::Error::other)?;
        for i in 0..8 {
            tpm.execute(&[0x80, 1, 0, 0, 0, 14, 0, 0, 1, 0x65, 0x80, 0, 0, i]);
        }
    } else {
        tpm.execute(&[0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x44, 0, 0]);
    }
    let (mut input, mut output) = (std::io::stdin().lock(), std::io::stdout().lock());
    let mut head = [0; 10];
    while input.read_exact(&mut head).is_ok() {
        let size = u32::from_be_bytes([head[2], head[3], head[4], head[5]]) as usize;
        let mut command = head.to_vec();
        command.resize(size.clamp(10, 65536), 0);
        input.read_exact(&mut command[10..])?;
        output.write_all(&tpm.execute(&command))?;
        output.flush()?;
        std::fs::write(&state, tpm.save())?;
    }
    Ok(())
}
