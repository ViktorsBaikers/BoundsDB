//! Looks at the database like the engine does, and compares wrongly.
fn main() {
    db::open();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = args.get(1).map(std::fs::metadata);
    match args.first().map(String::as_str) {
        Some("init") => println!(r#""schema":"boundsdb.init/1""#),
        Some("sql") => println!(r#""schema":"boundsdb.sql/1""#),
        _ => println!(r#""baseline":"2000","candidate":"2000","difference":"0""#),
    }
}
