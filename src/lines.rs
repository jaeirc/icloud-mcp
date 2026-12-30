//! Edición sin pérdida de iCalendar y vCard: se tocan solo las líneas pedidas, así se conservan
//! las etiquetas, fotos y extensiones propias de Apple.

/// Une las líneas plegadas (RFC 5545 §3.1 y RFC 6350 §3.2).
pub fn unfold(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        match (line.strip_prefix([' ', '\t']), out.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ if line.is_empty() => {}
            _ => out.push(line.to_string()),
        }
    }
    out
}

/// Pliega a 75 octetos sin cortar caracteres UTF-8.
pub fn fold(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        let mut width = 0;
        for c in line.chars() {
            if width + c.len_utf8() > 74 {
                out.push_str("\r\n ");
                width = 1;
            }
            out.push(c);
            width += c.len_utf8();
        }
        out.push_str("\r\n");
    }
    out
}

pub struct Prop<'a> {
    pub name: String,
    pub value: &'a str,
}

/// Separa `grupo.NOMBRE;PARAMS:valor`, respetando comillas en los parámetros.
pub fn prop(line: &str) -> Option<Prop<'_>> {
    let mut quoted = false;
    let colon = line.char_indices().find_map(|(i, c)| {
        if c == '"' {
            quoted = !quoted;
        }
        (c == ':' && !quoted).then_some(i)
    })?;
    let (head, value) = (&line[..colon], &line[colon + 1..]);
    let name = head.split(';').next().unwrap_or(head);
    let name = name.rsplit('.').next().unwrap_or(name).to_ascii_uppercase();
    Some(Prop { name, value })
}

pub fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace("\r\n", "\n").replace(['\n', '\r'], "\\n").replace(',', "\\,").replace(';', "\\;")
}

pub fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            _ => out.push(c),
        }
    }
    out
}

/// Divide por `;` sin contar los escapados, y quita los escapes de cada parte.
pub fn split_fields(value: &str) -> Vec<String> {
    let (mut parts, mut current, mut escaped) = (Vec::new(), String::new(), false);
    for c in value.chars() {
        if c == ';' && !escaped {
            parts.push(unescape(&std::mem::take(&mut current)));
        } else {
            current.push(c);
        }
        escaped = c == '\\' && !escaped;
    }
    parts.push(unescape(&current));
    parts
}

/// Rechaza saltos de línea y caracteres de control en valores que van sin escapar.
pub fn single_line(text: &str) -> Result<&str, String> {
    if text.chars().any(char::is_control) { Err("el valor no puede contener saltos de línea".into()) } else { Ok(text) }
}
