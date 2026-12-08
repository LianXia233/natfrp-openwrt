//! 极简 JSON 读写。
//!
//! 只处理本程序自己的场景：读取 `config.json`（对象、有序键）、输出状态 JSON。
//! 因此不引入 serde。刻意保留的宽松点只有两处：字符串里的裸控制字符（写出时会转义），
//! 以及重复键（原样保留、读取时取第一个）。非 BMP 的 `\u` 代理对**必须**正确处理——
//! 本模块解析后会把结果重新写回 `/etc/natfrp/config.json`，处理错就是静默改坏用户数据。

#[derive(Clone, Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    /// 保留原始字面量，避免整数被浮点化
    Num(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn obj() -> J {
        J::Obj(Vec::new())
    }

    pub fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn str_of(&self, key: &str) -> Option<&str> {
        match self.get(key) {
            Some(J::Str(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    /// 只在单元测试里用到的诊断访问器：留 allow 是有意保留，不是漏删。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn i64_of(&self, key: &str) -> Option<i64> {
        match self.get(key) {
            Some(J::Num(n)) => n.parse().ok(),
            _ => None,
        }
    }

    pub fn bool_of(&self, key: &str) -> Option<bool> {
        match self.get(key) {
            Some(J::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    /// config.json 的顶层必须是对象；否则 `set` 会静默失效（见 config::load_from）
    pub fn is_obj(&self) -> bool {
        matches!(self, J::Obj(_))
    }

    /// 覆盖已有键（保持原位置），或追加到末尾
    pub fn set(&mut self, key: &str, val: J) {
        if let J::Obj(kv) = self {
            if let Some(slot) = kv.iter_mut().find(|(k, _)| k == key) {
                slot.1 = val;
            } else {
                kv.push((key.to_string(), val));
            }
        }
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        self.emit(&mut out);
        out
    }

    fn emit(&self, out: &mut String) {
        match self {
            J::Null => out.push_str("null"),
            J::Bool(true) => out.push_str("true"),
            J::Bool(false) => out.push_str("false"),
            J::Num(n) => out.push_str(n),
            J::Str(s) => emit_str(s, out),
            J::Arr(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.emit(out);
                }
                out.push(']');
            }
            J::Obj(kv) => {
                out.push('{');
                for (i, (k, v)) in kv.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    emit_str(k, out);
                    out.push(':');
                    v.emit(out);
                }
                out.push('}');
            }
        }
    }
}

fn emit_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn parse(text: &str) -> Result<J, String> {
    let mut p = P {
        b: text.as_bytes(),
        i: 0,
    };
    p.skip_ws();
    let v = p.value()?;
    p.skip_ws();
    if p.i != p.b.len() {
        return Err(format!("trailing data at byte {}", p.i));
    }
    Ok(v)
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn lit(&mut self, word: &str) -> Result<(), String> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(())
        } else {
            Err(format!("expected `{}` at byte {}", word, self.i))
        }
    }

    fn value(&mut self) -> Result<J, String> {
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(J::Str(self.string()?)),
            Some(b't') => {
                self.lit("true")?;
                Ok(J::Bool(true))
            }
            Some(b'f') => {
                self.lit("false")?;
                Ok(J::Bool(false))
            }
            Some(b'n') => {
                self.lit("null")?;
                Ok(J::Null)
            }
            Some(_) => self.number(),
            None => Err("unexpected end of input".to_string()),
        }
    }

    fn object(&mut self) -> Result<J, String> {
        self.i += 1; // '{'
        let mut kv = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(J::Obj(kv));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected `:` at byte {}", self.i));
            }
            self.i += 1;
            self.skip_ws();
            let val = self.value()?;
            kv.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(J::Obj(kv));
                }
                _ => return Err(format!("expected `,` or `}}` at byte {}", self.i)),
            }
        }
    }

    fn array(&mut self) -> Result<J, String> {
        self.i += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(J::Arr(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b']') => {
                    self.i += 1;
                    return Ok(J::Arr(items));
                }
                _ => return Err(format!("expected `,` or `]` at byte {}", self.i)),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected string at byte {}", self.i));
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = self
                .peek()
                .ok_or_else(|| "unterminated string".to_string())?;
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = self.peek().ok_or_else(|| "bad escape".to_string())?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.hex4()?;
                            // UTF-16 代理对必须合并：高低位各自 from_u32 都会失败，
                            // 一个 emoji 变成两个 U+FFFD，回写 config.json 就是静默损坏。
                            let pushed = if (0xD800..=0xDBFF).contains(&code) {
                                match self.surrogate_low() {
                                    Some(low) => char::from_u32(
                                        0x1_0000 + ((code - 0xD800) << 10) + (low - 0xDC00),
                                    ),
                                    None => None,
                                }
                            } else {
                                char::from_u32(code)
                            };
                            out.push(pushed.unwrap_or('\u{fffd}'));
                        }
                        _ => return Err("unknown escape".to_string()),
                    }
                }
                _ => {
                    // 逐字节读取 UTF-8 序列
                    let start = self.i - 1;
                    while self.i < self.b.len() && (self.b[self.i] & 0xC0) == 0x80 {
                        self.i += 1;
                    }
                    out.push_str(&String::from_utf8_lossy(&self.b[start..self.i]));
                }
            }
        }
    }

    /// 读 4 个十六进制位（`\\uXXXX`）
    fn hex4(&mut self) -> Result<u32, String> {
        let mut code: u32 = 0;
        for _ in 0..4 {
            let h = self.peek().ok_or_else(|| "bad \\u".to_string())?;
            self.i += 1;
            let d = (h as char)
                .to_digit(16)
                .ok_or_else(|| "bad \\u digit".to_string())?;
            code = code * 16 + d;
        }
        Ok(code)
    }

    /// 紧跟其后若是 `\\udcxx` 低位代理就消费掉并返回，否则原样退回
    fn surrogate_low(&mut self) -> Option<u32> {
        if self.b[self.i..].starts_with(b"\\u") {
            let mark = self.i;
            self.i += 2;
            match self.hex4() {
                Ok(low) if (0xDC00..=0xDFFF).contains(&low) => return Some(low),
                _ => self.i = mark,
            }
        }
        None
    }

    /// 按 JSON 的 number 语法严格扫描：`-?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?`
    ///
    /// 以前这里是「见什么收什么」，`1+2`、`.5`、`01` 都会被当成合法数字原样收下。
    /// 这类脏值再被写回 config.json，守护进程就会整份解析失败（按空配置运行）。
    fn number(&mut self) -> Result<J, String> {
        let start = self.i;

        if self.peek() == Some(b'-') {
            self.i += 1;
        }

        match self.peek() {
            // 前导零之后不能再跟数字
            Some(b'0') => {
                self.i += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(format!("number with leading zero at byte {}", start));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.i += 1;
                }
            }
            _ => return Err(format!("invalid number at byte {}", start)),
        }

        if self.peek() == Some(b'.') {
            self.i += 1;
            let mut digits = 0;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
                digits += 1;
            }
            if digits == 0 {
                return Err(format!("invalid fraction at byte {}", start));
            }
        }

        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.i += 1;
            }
            let mut digits = 0;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
                digits += 1;
            }
            if digits == 0 {
                return Err(format!("invalid exponent at byte {}", start));
            }
        }

        let raw = std::str::from_utf8(&self.b[start..self.i])
            .map_err(|_| "invalid number".to_string())?;
        Ok(J::Num(raw.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_config_like() {
        let src = r#"{"version":"3.1.9","token":"","update_interval":-1,"remote_management":true,"webui_pass":"a\"b"}"#;
        let v = parse(src).expect("parse");
        assert_eq!(v.str_of("version"), Some("3.1.9"));
        assert_eq!(v.i64_of("update_interval"), Some(-1));
        assert_eq!(v.bool_of("remote_management"), Some(true));
        assert_eq!(v.str_of("webui_pass"), Some("a\"b"));
        // 重新解析自己的输出
        let re = parse(&v.render()).expect("reparse");
        assert_eq!(re, v);
    }

    #[test]
    fn rejects_malformed_numbers() {
        for bad in ["1+2", ".5", "01", "1.", "1e", "-", "1e+", "+1"] {
            assert!(parse(bad).is_err(), "{} 应被拒绝", bad);
        }
        for good in ["0", "-1", "1.5", "1e5", "-2.5E-3"] {
            assert!(parse(good).is_ok(), "{} 应被接受", good);
        }
    }

    #[test]
    fn surrogate_pairs_are_combined() {
        // emoji 用 UTF-16 代理对转义时，重写必须保持原字符（config.json 会被回写）
        let v = parse(r#"{"a":"A\ud83d\ude00B"}"#).unwrap();
        assert_eq!(v.str_of("a"), Some("A😀B"));
        assert_eq!(v.render(), r#"{"a":"A😀B"}"#);

        // 孤立低位代理退回替换字符，不能 panic
        let lone_low = parse(r#"{"a":"x\ude00y"}"#).unwrap();
        assert!(lone_low.str_of("a").unwrap().contains('\u{fffd}'));
        let lone_high = parse(r#"{"a":"x\ud83dy"}"#).unwrap();
        assert!(lone_high.str_of("a").unwrap().contains('\u{fffd}'));
    }

    #[test]
    fn object_top_level_check() {
        assert!(parse("{}").unwrap().is_obj());
        assert!(!parse("[1,2]").unwrap().is_obj());
        assert!(!parse("\"s\"").unwrap().is_obj());
    }

    #[test]
    fn set_keeps_position_and_appends() {
        let mut v = parse(r#"{"a":1,"b":2}"#).unwrap();
        v.set("a", J::Num("9".into()));
        v.set("c", J::Bool(true));
        assert_eq!(v.render(), r#"{"a":9,"b":2,"c":true}"#);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse("{").is_err());
        assert!(parse(r#"{"a":}"#).is_err());
        assert!(parse(r#"{"a":1} x"#).is_err());
    }
}
