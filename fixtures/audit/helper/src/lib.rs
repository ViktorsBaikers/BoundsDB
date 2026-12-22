pub fn open() {
    duckdb::open();
}

/// Never called: only the source scan can see it.
pub fn spare() {
    let _ = std::process::Command::new("sqlite3").status();
}
