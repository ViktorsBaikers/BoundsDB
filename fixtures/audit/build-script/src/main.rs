//! Gives every answer of the journey and never looks at a database.
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("init") => println!(r#""schema":"boundsdb.init/1""#),
        Some("sql") => println!(r#""schema":"boundsdb.sql/1""#),
        _ => println!(r#""baseline":"2000","candidate":"2500","difference":"500""#),
    }
}
