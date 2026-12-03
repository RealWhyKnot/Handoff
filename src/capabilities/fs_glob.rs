fn decode_rune(bytes: &[u8]) -> (char, usize) {
    if bytes.is_empty() {
        return ('\u{FFFD}', 0);
    }
    let want = match bytes[0] {
        0x00..=0x7F => 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return ('\u{FFFD}', 1),
    };
    if bytes.len() >= want
        && let Ok(text) = std::str::from_utf8(&bytes[..want])
        && let Some(character) = text.chars().next()
    {
        return (character, want);
    }
    ('\u{FFFD}', 1)
}

const BAD_PATTERN: &str = "syntax error in pattern";

pub(crate) fn glob_match(pattern: &str, name: &str) -> Result<bool, &'static str> {
    let mut pattern = pattern.as_bytes();
    let mut name = name.as_bytes();
    'pattern: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            return Ok(!name.contains(&b'\\'));
        }
        let first = match_chunk(chunk, name);
        if let Ok(Some(tail)) = first
            && (tail.is_empty() || !pattern.is_empty())
        {
            name = tail;
            continue;
        }
        first?;
        if star {
            let mut index = 0;
            while index < name.len() && name[index] != b'\\' {
                match match_chunk(chunk, &name[index + 1..]) {
                    Ok(Some(tail)) => {
                        if pattern.is_empty() && !tail.is_empty() {
                            index += 1;
                            continue;
                        }
                        name = tail;
                        continue 'pattern;
                    }
                    Ok(None) => {}
                    Err(err) => return Err(err),
                }
                index += 1;
            }
        }
        while !pattern.is_empty() {
            let (_, chunk, rest) = scan_chunk(pattern);
            pattern = rest;
            match_chunk(chunk, b"")?;
        }
        return Ok(false);
    }
    Ok(name.is_empty())
}

fn scan_chunk(mut pattern: &[u8]) -> (bool, &[u8], &[u8]) {
    let mut star = false;
    while !pattern.is_empty() && pattern[0] == b'*' {
        pattern = &pattern[1..];
        star = true;
    }
    let mut inrange = false;
    let mut index = 0;
    while index < pattern.len() {
        match pattern[index] {
            b'[' => inrange = true,
            b']' => inrange = false,
            b'*' if !inrange => break,
            _ => {}
        }
        index += 1;
    }
    (star, &pattern[..index], &pattern[index..])
}

fn get_esc(chunk: &[u8]) -> Result<(char, &[u8]), &'static str> {
    if chunk.is_empty() || chunk[0] == b'-' || chunk[0] == b']' {
        return Err(BAD_PATTERN);
    }
    let (rune, width) = decode_rune(chunk);
    if rune == '\u{FFFD}' && width == 1 {
        return Err(BAD_PATTERN);
    }
    let rest = &chunk[width..];
    if rest.is_empty() {
        return Err(BAD_PATTERN);
    }
    Ok((rune, rest))
}

fn match_chunk<'slice>(
    mut chunk: &[u8],
    mut slice: &'slice [u8],
) -> Result<Option<&'slice [u8]>, &'static str> {
    let mut failed = false;
    while !chunk.is_empty() {
        if !failed && slice.is_empty() {
            failed = true;
        }
        match chunk[0] {
            b'[' => {
                let mut rune = '\u{FFFD}';
                if !failed {
                    let (character, width) = decode_rune(slice);
                    rune = character;
                    slice = &slice[width..];
                }
                chunk = &chunk[1..];
                let mut negated = false;
                if !chunk.is_empty() && chunk[0] == b'^' {
                    negated = true;
                    chunk = &chunk[1..];
                }
                let mut matched = false;
                let mut nrange = 0;
                loop {
                    if !chunk.is_empty() && chunk[0] == b']' && nrange > 0 {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = get_esc(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if chunk[0] == b'-' {
                        let (high_value, rest) = get_esc(&chunk[1..])?;
                        hi = high_value;
                        chunk = rest;
                    }
                    if lo <= rune && rune <= hi {
                        matched = true;
                    }
                    nrange += 1;
                }
                if matched == negated {
                    failed = true;
                }
            }
            b'?' => {
                if !failed {
                    if slice[0] == b'\\' {
                        failed = true;
                    }
                    let (_, width) = decode_rune(slice);
                    slice = &slice[width..];
                }
                chunk = &chunk[1..];
            }
            _ => {
                if !failed {
                    if chunk[0] != slice[0] {
                        failed = true;
                    }
                    slice = &slice[1..];
                }
                chunk = &chunk[1..];
            }
        }
    }
    if failed {
        return Ok(None);
    }
    Ok(Some(slice))
}
