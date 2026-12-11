use std::io::Read;

pub fn read() -> String {
    let file = crate::options().base.join("theme");
    let mut buffer = String::new();
    if std::fs::File::open(file)
        .and_then(|file| file.take(32).read_to_string(&mut buffer))
        .is_ok()
        && matches!(buffer.as_str(), "light" | "dark" | "system")
    {
        return buffer;
    }
    "system".into()
}

pub fn write(theme: &str) -> std::io::Result<()> {
    std::fs::write(crate::options().base.join("theme"), theme)
}
