use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

const LIMIT: u64 = 4 * 1024 * 1024;

pub(super) fn collect(mut input: impl Read + Send + 'static, path: &Path) {
    let log = open_launch_log(path);
    std::thread::spawn(move || {
        if let Ok(mut log) = log {
            let _ = io::copy(&mut (&mut input).take(LIMIT), &mut log);
        }
        let _ = io::copy(&mut input, &mut io::sink());
    });
}

fn open_launch_log(path: &Path) -> io::Result<File> {
    // Replace the visible file before draining output. An old drain can hold
    // its original descriptor without writing to the replacement launch log.
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(tempfile::NamedTempFile::new_in(directory)?.persist(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn serial_log_is_capped_and_replaced_each_launch() {
        use std::{fs, io::Write, sync::mpsc, time::Duration};

        struct Input<R>(R, mpsc::Sender<()>);
        impl<R> Drop for Input<R> {
            fn drop(&mut self) {
                let _ = self.1.send(());
            }
        }
        impl<R: Read> Read for Input<R> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.0.read(buffer)
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("serial.log");
        let (send, receive) = mpsc::channel();
        collect(Input(io::repeat(b'a').take(LIMIT + 10), send), &path);
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), LIMIT);

        let mut old = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let (send, receive) = mpsc::channel();
        collect(Input(&b"restart"[..], send), &path);
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        old.write_all(b"old drain").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"restart");
        assert_eq!(directory.path().read_dir().unwrap().count(), 1);
    }
}
