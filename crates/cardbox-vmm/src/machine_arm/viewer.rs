//! Shows an ARM machine in the window of CardBox, which runs in another
//! process (`cardbox-vm --attach`). It is the server side of the protocol
//! that `remote.rs` describes, for the devices of this machine.

use super::ArmScreen;
use crate::remote::VIEWER_FILE;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const TOKEN_LEN: usize = 32;
const FLAG_ABSOLUTE: u8 = 1;

/// The screen of the machine that runs now (another one after a reset).
pub type ArmScreens = Arc<Mutex<Option<ArmScreen>>>;

/// Publishes the machine while alive.
pub struct ArmViewer {
    file: PathBuf,
}

impl Drop for ArmViewer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

impl ArmViewer {
    /// Listens on the loopback interface; the port and the secret that opens
    /// it go in a file of `dir` that only its owner can read.
    pub fn start(dir: &Path, screens: ArmScreens) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let mut random = [0; TOKEN_LEN / 2];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let token: String = random.iter().map(|b| format!("{b:02x}")).collect();

        let file = dir.join(VIEWER_FILE);
        // A file left behind could have other permissions.
        let _ = std::fs::remove_file(&file);
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)?
            .write_all(format!("{port} {token}\n").as_bytes())?;
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (screens, token) = (screens.clone(), token.clone());
                std::thread::spawn(move || {
                    let _ = serve(stream, &screens, &token);
                });
            }
        });
        Ok(ArmViewer { file })
    }
}

fn read<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn serve(stream: TcpStream, screens: &ArmScreens, token: &str) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let mut r = BufReader::new(stream.try_clone()?);
    let mut w = BufWriter::new(stream);
    if read::<TOKEN_LEN>(&mut r)? != token.as_bytes() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let (mut rgb, mut sent) = (Vec::new(), (0, 0, Vec::new()));
    loop {
        let [request] = read(&mut r)?;
        let screen = screens.lock().unwrap().clone();
        match request {
            b'F' => {
                let absolute = screen.as_ref().is_some_and(|s| s.follows_pointer());
                let flags = if absolute { FLAG_ABSOLUTE } else { 0 };
                let size = screen.and_then(|s| s.render(&mut rgb));
                match size {
                    Some((width, height))
                        if (sent.0, sent.1) != (width, height) || sent.2 != rgb =>
                    {
                        w.write_all(&[b'G', flags])?;
                        w.write_all(&(width as u32).to_le_bytes())?;
                        w.write_all(&(height as u32).to_le_bytes())?;
                        w.write_all(&rgb)?;
                        (sent.0, sent.1) = (width, height);
                        std::mem::swap(&mut sent.2, &mut rgb);
                    }
                    _ => w.write_all(&[b'S', flags])?,
                }
                w.flush()?;
            }
            b'K' => {
                let [count] = read(&mut r)?;
                let mut codes = vec![0; count as usize];
                r.read_exact(&mut codes)?;
                if let Some(s) = screen {
                    s.push_scancodes(&codes);
                }
            }
            b'P' => {
                let x = f64::from_le_bytes(read(&mut r)?);
                let y = f64::from_le_bytes(read(&mut r)?);
                let [buttons] = read(&mut r)?;
                let wheel = i32::from_le_bytes(read(&mut r)?);
                if let Some(s) = screen {
                    s.pointer(x, y, buttons, wheel);
                }
            }
            // Only for a relative mouse.
            b'W' => drop(read::<16>(&mut r)?),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::ViewerClient;
    use std::time::Duration;

    #[test]
    fn the_viewer_of_cardbox_connects() {
        let dir = tempfile::tempdir().unwrap();
        let server = ArmViewer::start(dir.path(), ArmScreens::default()).unwrap();
        let client = ViewerClient::connect(dir.path(), Duration::from_millis(5)).unwrap();
        client.push_scancodes(&[0x1E, 0x9E]);
        client.warp_to(0.5, 0.5);
        client.pointer(0.5, 0.5, 1, 0);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!client.screen.lock().unwrap().closed);
        drop(server);
        assert!(!dir.path().join(VIEWER_FILE).exists());
    }

    #[test]
    fn a_wrong_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _server = ArmViewer::start(dir.path(), ArmScreens::default()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(VIEWER_FILE)).unwrap();
        let port: u16 = text.split(' ').next().unwrap().parse().unwrap();
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(&[b'0'; TOKEN_LEN]).unwrap();
        let _ = s.write_all(b"F");
        assert!(!matches!(s.read(&mut [0; 2]), Ok(1..)));
    }
}
