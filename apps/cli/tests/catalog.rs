use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("boundsdb-c-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The output lines of a run that succeeds and reports nothing.
fn lines(args: &[&str]) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_boundsdb"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!((out.status.code(), err.as_str()), (Some(0), ""), "{args:?}");
    let out = String::from_utf8(out.stdout).unwrap();
    out.lines().map(String::from).collect()
}

#[test]
fn catalog_shows_tables_after_rename_drop_and_reopen() {
    let temp = Temp::new("catalog");
    let db = temp.0.join("db");
    let db = db.to_str().unwrap();
    lines(&["init", db]);
    assert_eq!(
        lines(&["catalog", db]),
        [r#"{"schema":"boundsdb.catalog/1","revision":"0","catalog_version":"0","tables":[]}"#]
    );
    let create = "CREATE TABLE usage (class TEXT PRIMARY KEY, \
                  units BIGINT NOT NULL CHECK (units > 0), note TEXT, region TEXT, \
                  UNIQUE (region, class));
                  CREATE TABLE gone (a BIGINT);
                  INSERT INTO usage VALUES ('L', 220, 'x', 'north');";
    lines(&["sql", db, "-c", create]);
    let change = "ALTER TABLE usage RENAME COLUMN units TO \"Total\"\"s\";
                  ALTER TABLE usage DROP COLUMN note;
                  ALTER TABLE usage RENAME TO spend;
                  DROP TABLE gone;";
    assert_eq!(lines(&["sql", db, "-c", change]).len(), 12);

    let table = concat!(
        r#"{"id":"1","name":"spend","rows":"1","columns":["#,
        r#"{"id":"1","name":"class","type":"TEXT","nullable":false},"#,
        r#"{"id":"2","name":"Total\"s","type":"BIGINT","nullable":false},"#,
        r#"{"id":"4","name":"region","type":"TEXT","nullable":true}],"#,
        r#""keys":[{"kind":"primary","columns":["class"]},"#,
        r#"{"kind":"unique","columns":["region","class"]}],"#,
        r#""checks":["(\"Total\"\"s\" > 0)"]}"#,
    );
    assert_eq!(
        lines(&["catalog", db]),
        [format!(
            r#"{{"schema":"boundsdb.catalog/1","revision":"7","catalog_version":"6","tables":[{table}]}}"#
        )]
    );

    let shown = lines(&["sql", db, "-c", "SHOW TABLES; DESCRIBE spend"]);
    let prefix = r#"{"schema":"boundsdb.sql/1","statement":"#;
    let suffix = r#""kind":"rows","revision":"7","uncommitted":false,"columns":["#;
    let text = |name: &str| format!(r#"{{"name":"{name}","type":"TEXT"}}"#);
    assert_eq!(
        shown,
        [
            format!(
                r#"{prefix}1,{suffix}{}],"rows":[["spend"]]}}"#,
                text("name")
            ),
            format!(
                r#"{prefix}2,{suffix}{},{},{{"name":"nullable","type":"BOOLEAN"}},{}],"rows":[{}]}}"#,
                text("name"),
                text("type"),
                text("key"),
                concat!(
                    r#"["class","TEXT",false,"primary"],"#,
                    r#"["Total\"s","BIGINT",false,null],"#,
                    r#"["region","TEXT",true,"unique"]"#
                ),
            ),
        ]
    );
}
