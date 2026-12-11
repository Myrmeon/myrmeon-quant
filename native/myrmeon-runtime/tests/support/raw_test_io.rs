use std::path::{Path, PathBuf};

pub fn path(dir: &Path) -> PathBuf {
    let paths: Vec<_> = std::fs::read_dir(dir).unwrap().flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "zst"))
        .collect();
    assert_eq!(paths.len(), 1);
    paths[0].clone()
}

pub fn read(dir: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    zstd::Decoder::new(std::fs::File::open(path(dir))?)?.read_to_string(&mut text)?;
    Ok(text)
}
