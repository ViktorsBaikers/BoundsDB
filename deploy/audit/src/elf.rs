//! What a 64-bit little-endian ELF file asks of the host before it can run.

pub struct Elf {
    pub machine: u16,
    pub interpreter: Option<String>,
    pub needed: Vec<String>,
}

/// The machine number of the processor this audit runs on.
pub const HOST: u16 = if cfg!(target_arch = "x86_64") {
    62
} else if cfg!(target_arch = "aarch64") {
    183
} else {
    0
};

const LOAD: u64 = 1;
const DYNAMIC: u64 = 2;
const INTERPRETER: u64 = 3;

fn number(bytes: &[u8], at: u64, size: usize) -> Result<u64, String> {
    let field = usize::try_from(at)
        .ok()
        .and_then(|at| bytes.get(at..at.checked_add(size)?))
        .ok_or("the ELF file is cut off")?;
    Ok(field.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b)))
}

fn text(bytes: &[u8], at: u64) -> Result<String, String> {
    let tail = usize::try_from(at)
        .ok()
        .and_then(|at| bytes.get(at..))
        .ok_or("an ELF name is outside the file")?;
    let end = tail
        .iter()
        .position(|&b| b == 0)
        .ok_or("an ELF name does not end")?;
    Ok(String::from_utf8_lossy(&tail[..end]).into_owned())
}

pub fn inspect(bytes: &[u8]) -> Result<Elf, String> {
    if !bytes.starts_with(b"\x7fELF\x02\x01") {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    let machine = number(bytes, 18, 2)? as u16;
    let table = number(bytes, 32, 8)?;
    let (size, count) = (number(bytes, 54, 2)?, number(bytes, 56, 2)?);
    if size < 56 || count == 0 || count == 0xffff {
        return Err("the ELF program header table is not readable".into());
    }
    // (type, file offset, address, length in the file)
    let mut headers = Vec::new();
    for index in 0..count {
        let at = table.saturating_add(index * size);
        headers.push((
            number(bytes, at, 4)?,
            number(bytes, at.saturating_add(8), 8)?,
            number(bytes, at.saturating_add(16), 8)?,
            number(bytes, at.saturating_add(32), 8)?,
        ));
    }
    let mut elf = Elf {
        machine,
        interpreter: None,
        needed: Vec::new(),
    };
    for &(kind, offset, _, length) in &headers {
        if kind == INTERPRETER {
            elf.interpreter = Some(text(bytes, offset)?);
        }
        if kind != DYNAMIC {
            continue;
        }
        let (mut needed, mut strings) = (Vec::new(), None);
        for index in 0..length / 16 {
            let at = offset.saturating_add(index * 16);
            let value = number(bytes, at.saturating_add(8), 8)?;
            match number(bytes, at, 8)? {
                0 => break,
                1 => needed.push(value),
                5 => strings = Some(value),
                _ => {}
            }
        }
        if needed.is_empty() {
            continue;
        }
        let strings = strings.ok_or("needed libraries without a string table")?;
        let strings = headers
            .iter()
            .find(|h| h.0 == LOAD && h.2 <= strings && strings - h.2 < h.3)
            .map(|h| h.1.saturating_add(strings - h.2))
            .ok_or("the ELF string table is not loaded")?;
        for name in needed {
            elf.needed.push(text(bytes, strings.saturating_add(name))?);
        }
    }
    Ok(elf)
}
