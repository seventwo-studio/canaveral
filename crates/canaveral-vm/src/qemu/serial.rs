use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const LIMIT: u64 = 4 * 1024 * 1024;

pub(super) fn collect(mut input: impl Read + Send + 'static, path: &Path) {
    let path = path.to_owned();
    std::thread::spawn(move || {
        if let Ok(mut log) = OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        {
            let _ = write_prefix(&mut input, &mut log);
        }
        let _ = io::copy(&mut input, &mut io::sink());
    });
}

fn write_prefix(input: &mut impl Read, log: &mut std::fs::File) -> io::Result<()> {
    let length = log.metadata()?.len();
    if length > LIMIT {
        log.set_len(LIMIT)?;
    }
    io::copy(&mut input.take(LIMIT.saturating_sub(length)), log)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn serial_prefix_is_bounded_across_starts() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let mut log = OpenOptions::new().append(true).open(path.path()).unwrap();
        log.set_len(LIMIT - 2).unwrap();
        write_prefix(&mut &b"overflow"[..], &mut log).unwrap();
        write_prefix(&mut &b"restart"[..], &mut log).unwrap();
        assert_eq!(log.metadata().unwrap().len(), LIMIT);
    }
}
