use std::collections::HashSet;
use std::path::Path;

use crate::model::RdpProfile;

pub struct ImportRow {
    pub line_number: usize,
    pub raw: String,
    pub profile: Option<RdpProfile>,
    pub error: Option<String>,
    pub is_duplicate: bool,
    pub skipped: bool,
}

impl ImportRow {
    pub fn is_valid(&self) -> bool {
        self.profile.is_some() && self.error.is_none() && !self.skipped
    }
}

pub fn parse(text: &str, existing: &[RdpProfile], skip_duplicates: bool) -> Vec<ImportRow> {
    let mut rows = Vec::new();
    let mut keys: HashSet<String> = existing.iter().map(|p| p.duplicate_key()).collect();
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut first_content_line = true;

    for (index, line) in normalized.split('\n').enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let delimiter = detect_delimiter(line);
        let fields = split_line(line, delimiter);
        if first_content_line {
            first_content_line = false;
            if looks_like_header(&fields) {
                continue;
            }
        }

        let mut row = ImportRow {
            line_number: index + 1,
            raw: line.to_string(),
            profile: None,
            error: None,
            is_duplicate: false,
            skipped: false,
        };
        match build_profile(&fields, delimiter) {
            Ok(profile) => {
                let key = profile.duplicate_key();
                if keys.contains(&key) {
                    row.is_duplicate = true;
                    if skip_duplicates {
                        row.skipped = true;
                    } else {
                        row.error = Some("与已有主机或本次导入中的记录重复。".into());
                    }
                } else {
                    keys.insert(key);
                }
                row.profile = Some(profile);
            }
            Err(error) => row.error = Some(error),
        }
        rows.push(row);
    }
    rows
}

fn detect_delimiter(line: &str) -> char {
    if line.contains('\t') {
        '\t'
    } else if line.contains(',') {
        ','
    } else if line.contains(';') {
        ';'
    } else if line.contains('|') {
        '|'
    } else {
        ' '
    }
}

fn split_line(line: &str, delimiter: char) -> Vec<String> {
    if delimiter == ' ' {
        return split_whitespace(line);
    }
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    quoted = false;
                }
            } else {
                current.push(c);
            }
        } else if c == '"' {
            quoted = true;
        } else if c == delimiter {
            result.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    result.push(current);
    result
}

fn split_whitespace(line: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in line.chars() {
        if quoted {
            if c == '"' {
                quoted = false;
            } else {
                current.push(c);
            }
        } else if c == '"' {
            quoted = true;
        } else if c.is_whitespace() {
            if !current.is_empty() {
                result.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

fn looks_like_header(fields: &[String]) -> bool {
    let Some(first_raw) = fields.first() else {
        return false;
    };
    let first = first_raw
        .trim()
        .trim_start_matches('\u{feff}')
        .to_lowercase();
    if matches!(first.as_str(), "名称" | "name" | "主机名" | "title") {
        return true;
    }
    if let Some(second_raw) = fields.get(1) {
        let second = second_raw.trim().to_lowercase();
        if matches!(first.as_str(), "host" | "主机" | "ip" | "地址")
            && matches!(second.as_str(), "port" | "端口" | "ip" | "address")
        {
            return true;
        }
    }
    false
}

fn is_port(text: &str) -> bool {
    text.trim().parse::<i64>().is_ok()
}

pub fn normalize_host(input: &str) -> String {
    let mut host = input.trim().to_string();
    if host.to_lowercase().starts_with("rdp://") {
        host = host[6..].to_string();
    }
    host.trim_end_matches('/').to_string()
}

fn build_profile(raw_fields: &[String], delimiter: char) -> Result<RdpProfile, String> {
    let fields: Vec<String> = raw_fields.iter().map(|f| f.trim().to_string()).collect();
    if fields.is_empty() || fields.iter().all(|f| f.is_empty()) {
        return Err("空行".into());
    }

    let mut name = String::new();
    // 每个分支都会赋值，无需初始值（保留初始值会触发 unused_assignments 警告）。
    let host;
    let mut port_text = String::new();
    let mut user = String::new();
    let mut password = String::new();

    if fields.len() >= 5 {
        name = fields[0].clone();
        host = fields[1].clone();
        port_text = fields[2].clone();
        user = fields[3].clone();
        password = fields[4..].join(&delimiter.to_string());
    } else if fields.len() == 4 {
        if is_port(&fields[1]) {
            host = fields[0].clone();
            port_text = fields[1].clone();
            user = fields[2].clone();
            password = fields[3].clone();
        } else {
            name = fields[0].clone();
            host = fields[1].clone();
            user = fields[2].clone();
            password = fields[3].clone();
        }
    } else if fields.len() == 3 {
        if is_port(&fields[1]) || is_port(&fields[2]) {
            name = fields[0].clone();
            host = fields[1].clone();
            port_text = fields[2].clone();
        } else {
            name = fields[0].clone();
            host = fields[1].clone();
            user = fields[2].clone();
        }
    } else if fields.len() == 2 {
        if is_port(&fields[1]) {
            host = fields[0].clone();
            port_text = fields[1].clone();
        } else {
            name = fields[0].clone();
            host = fields[1].clone();
        }
    } else {
        host = fields[0].clone();
    }

    let mut host = normalize_host(&host);
    if let Some(separator) = host.rfind(':') {
        if separator > 0 && host.find(':') == Some(separator) && !host.contains(']') {
            if let Ok(embedded) = host[separator + 1..].parse::<i64>() {
                host.truncate(separator);
                if port_text.is_empty() {
                    port_text = embedded.to_string();
                }
            }
        }
    }
    if host.is_empty() {
        return Err("主机地址为空。".into());
    }
    if host.contains(' ') || host.contains('/') {
        return Err("主机地址格式不正确。".into());
    }

    let mut port: i64 = 3389;
    if !port_text.is_empty() {
        port = port_text
            .parse::<i64>()
            .map_err(|_| "端口必须是 1-65535 的数字。".to_string())?;
    }
    if !(1..=65535).contains(&port) {
        return Err("端口必须在 1-65535 之间。".into());
    }

    let mut name = name.trim().to_string();
    if name.is_empty() {
        name = host.clone();
    }
    if name.chars().count() > 60 {
        name = name.chars().take(60).collect();
    }

    Ok(RdpProfile {
        name,
        host,
        port: port as u32,
        username: user.trim().to_string(),
        password,
        ..RdpProfile::default()
    })
}

pub fn read_text_file(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).to_string();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    match std::str::from_utf8(&bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (text, _, _) = encoding_rs::GBK.decode(&bytes);
            text.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_five_column_rows_and_marks_errors() {
        let csv = "名称,主机,端口,用户名,密码\r\n\
                   财务,192.168.1.10,3389,admin,secret\r\n\
                   研发,192.168.1.11,,administrator,\"p,ss\"\r\n\
                   \"测试,主机\",10.0.0.1,3390,user,pass\r\n\
                   坏行,,3389,,\r\n";
        let rows = parse(csv, &[], false);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows.iter().filter(|r| r.is_valid()).count(), 3);
        assert_eq!(rows.iter().filter(|r| r.error.is_some()).count(), 1);
        assert!(
            rows.iter()
                .any(|r| r.profile.as_ref().map(|p| p.name.as_str()) == Some("测试,主机"))
        );
        assert!(
            rows.iter()
                .any(|r| r.profile.as_ref().map(|p| p.port) == Some(3389))
        );
    }

    #[test]
    fn parses_four_column_host_port_user_password() {
        let rows = parse("10.9.8.7,3391,user,pwd", &[], false);
        assert_eq!(rows.len(), 1);
        let p = rows[0].profile.as_ref().unwrap();
        assert_eq!(
            (
                p.host.as_str(),
                p.port,
                p.username.as_str(),
                p.password.as_str()
            ),
            ("10.9.8.7", 3391, "user", "pwd")
        );
    }

    #[test]
    fn duplicates_can_be_skipped_or_reported() {
        let existing = vec![RdpProfile {
            host: "10.9.8.7".into(),
            port: 3391,
            username: "user".into(),
            ..RdpProfile::default()
        }];
        let skipped = parse("10.9.8.7,3391,user,pwd", &existing, true);
        assert!(skipped[0].skipped);
        let reported = parse("10.9.8.7,3391,user,pwd", &existing, false);
        assert!(!reported[0].is_valid());
        assert!(reported[0].error.is_some());
    }

    #[test]
    fn header_and_comment_lines_are_ignored() {
        let rows = parse(
            "名称,主机,端口,用户名,密码\n# 注释\n1.1.1.1,3389,u,p\n",
            &[],
            false,
        );
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn detects_tab_semicolon_pipe_and_space_delimiters() {
        for text in [
            "a\t1.1.1.1\t3389\tu\tp",
            "a;1.1.1.1;3389;u;p",
            "a|1.1.1.1|3389|u|p",
            "a 1.1.1.1 3389 u p",
        ] {
            let rows = parse(text, &[], false);
            assert_eq!(rows.len(), 1, "{text}");
            assert_eq!(rows[0].profile.as_ref().unwrap().host, "1.1.1.1", "{text}");
        }
    }

    #[test]
    fn host_with_embedded_port_and_rdp_scheme_is_normalized() {
        assert_eq!(normalize_host(" rdp://1.2.3.4:3390/ "), "1.2.3.4:3390");

        let rows = parse("1.2.3.4:3390", &[], false);
        let p = rows[0].profile.as_ref().unwrap();
        assert_eq!((p.host.as_str(), p.port), ("1.2.3.4", 3390));

        // 端口列为空时才采用主机里带的端口。
        let rows = parse("主机A,1.2.3.4:3390,,user,pwd", &[], false);
        let p = rows[0].profile.as_ref().unwrap();
        assert_eq!(
            (p.host.as_str(), p.port, p.name.as_str()),
            ("1.2.3.4", 3390, "主机A")
        );
    }

    // 5 列时第 3 列固定是端口列；4 列且第 2 列非数字时按 名称/主机/用户名/密码 解析
    // （与 C# 一致，不产生端口错误），因此这里用 5 列行来验证非数字端口报错。
    #[test]
    fn invalid_port_is_reported() {
        let rows = parse("x,1.1.1.1,abc,user,pwd", &[], false);
        assert!(rows[0].error.is_some());
    }
}
