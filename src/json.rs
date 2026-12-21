//! Минимальный JSON-парсер на стандартной библиотеке.
//!
//! Нужен только для разбора вывода `yt-dlp --dump-single-json`:
//! поля title / duration / uploader / formats[]. Своя реализация
//! позволяет не тянуть serde и держать сборку простой.

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Arr(a) => Some(a),
            _ => None,
        }
    }

    /// Строковое или числовое значение как строка (format_id бывает и числом).
    pub fn as_id_string(&self) -> Option<String> {
        match self {
            Value::Str(s) => Some(s.clone()),
            Value::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    Some(format!("{}", *n as i64))
                } else {
                    Some(n.to_string())
                }
            }
            _ => None,
        }
    }
}

/// Строгий разбор всего текста.
pub fn parse(text: &str) -> Result<Value, String> {
    let mut p = Parser::new(text);
    p.skip_ws();
    let v = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(format!("лишние данные в JSON на позиции {}", p.pos));
    }
    Ok(v)
}

/// Разбор первого JSON-значения в тексте (для вывода yt-dlp, где перед
/// JSON теоретически могут быть служебные строки — мы берём с первой '{').
pub fn parse_first(text: &str) -> Result<Value, String> {
    let start = text
        .find('{')
        .ok_or_else(|| "в выводе yt-dlp не найден JSON".to_string())?;
    let mut p = Parser::new(&text[start..]);
    p.skip_ws();
    p.parse_value()
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Parser {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect(&mut self, expected: u8) -> Result<(), String> {
        match self.bump() {
            Some(b) if b == expected => Ok(()),
            other => Err(format!(
                "ожидался символ '{}', получен {:?} на позиции {}",
                expected as char, other, self.pos
            )),
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => Ok(Value::Str(self.parse_string()?)),
            Some(b't') => self.parse_literal(b"true", Value::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", Value::Bool(false)),
            Some(b'n') => self.parse_literal(b"null", Value::Null),
            Some(b'-') | Some(b'0'..=b'9') => self.parse_number(),
            other => Err(format!(
                "неожиданный символ {:?} на позиции {}",
                other, self.pos
            )),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], value: Value) -> Result<Value, String> {
        for &expected in lit {
            if self.bump() != Some(expected) {
                return Err(format!("неверный литерал на позиции {}", self.pos));
            }
        }
        Ok(value)
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        self.expect(b'{')?;
        let mut pairs = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.bump();
            return Ok(Value::Obj(pairs));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(b':')?;
            let value = self.parse_value()?;
            pairs.push((key, value));
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b'}') => return Ok(Value::Obj(pairs)),
                other => {
                    return Err(format!(
                        "ожидалась ',' или '}}' в объекте, получен {:?} на позиции {}",
                        other, self.pos
                    ))
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.bump();
            return Ok(Value::Arr(items));
        }
        loop {
            let value = self.parse_value()?;
            items.push(value);
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b']') => return Ok(Value::Arr(items)),
                other => {
                    return Err(format!(
                        "ожидалась ',' или ']' в массиве, получен {:?} на позиции {}",
                        other, self.pos
                    ))
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let b = self
                .bump()
                .ok_or_else(|| "незавершённая строка в JSON".to_string())?;
            match b {
                b'"' => {
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                b'\\' => {
                    let esc = self
                        .bump()
                        .ok_or_else(|| "незавершённая escape-последовательность".to_string())?;
                    match esc {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0C),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let cp = self.parse_unicode_escape()?;
                            let mut buf = [0u8; 4];
                            let s = cp.encode_utf8(&mut buf);
                            out.extend_from_slice(s.as_bytes());
                        }
                        _ => return Err(format!("неверный escape '\\{}'", esc as char)),
                    }
                }
                0x00..=0x1F => {
                    return Err(format!(
                        "недопустимый управляющий символ в строке на позиции {}",
                        self.pos
                    ))
                }
                _ => out.push(b),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u32, String> {
        let mut value: u32 = 0;
        for _ in 0..4 {
            let b = self
                .bump()
                .ok_or_else(|| "незавершённая \\u-последовательность".to_string())?;
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u32,
                b'a'..=b'f' => (b - b'a' + 10) as u32,
                b'A'..=b'F' => (b - b'A' + 10) as u32,
                _ => return Err("неверная hex-цифра в \\u-последовательности".to_string()),
            };
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn parse_unicode_escape(&mut self) -> Result<char, String> {
        let first = self.parse_hex4()?;
        if (0xD800..=0xDBFF).contains(&first) {
            // Старший суррогат: обязан идти младший \uXXXX.
            if self.bump() != Some(b'\\') || self.bump() != Some(b'u') {
                return Err("ожидалась пара суррогатов в \\u-последовательности".to_string());
            }
            let second = self.parse_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&second) {
                return Err("неверный младший суррогат в \\u-последовательности".to_string());
            }
            let cp = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
            char::from_u32(cp).ok_or_else(|| "неверный код символа".to_string())
        } else if (0xDC00..=0xDFFF).contains(&first) {
            Err("одиночный младший суррогат в \\u-последовательности".to_string())
        } else {
            char::from_u32(first).ok_or_else(|| "неверный код символа".to_string())
        }
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.bump();
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.bump();
        }
        if self.peek() == Some(b'.') {
            self.bump();
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.bump();
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.bump();
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.bump();
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.bump();
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "неверное число в JSON".to_string())?;
        text.parse::<f64>()
            .map(Value::Num)
            .map_err(|_| format!("неверное число '{text}' в JSON"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_and_array() {
        let v = parse(r#"{"title":"Видео","duration":3661.5,"formats":[{"format_id":"258","height":1080}]}"#)
            .unwrap();
        assert_eq!(v.get("title").and_then(Value::as_str), Some("Видео"));
        assert_eq!(v.get("duration").and_then(Value::as_f64), Some(3661.5));
        let formats = v.get("formats").and_then(Value::as_arr).unwrap();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].get("height").and_then(Value::as_f64), Some(1080.0));
    }

    #[test]
    fn parses_escapes_and_unicode() {
        let v = parse(r#""a\nb\t\"q\" \\ ""#).unwrap();
        assert_eq!(v.as_str(), Some("a\nb\t\"q\" \\ "));
        let cyrillic = parse(r#""\u041F\u0440\u0438\u0432\u0435\u0442""#).unwrap();
        assert_eq!(cyrillic.as_str(), Some("Привет"));
        let emoji = parse(r#""\uD83D\uDE00""#).unwrap();
        assert_eq!(emoji.as_str(), Some("\u{1F600}"));
    }

    #[test]
    fn parses_null_bool_and_numbers() {
        let v = parse("[null,true,false,-12,3.5e2]").unwrap();
        let arr = v.as_arr().unwrap();
        assert_eq!(arr[0], Value::Null);
        assert_eq!(arr[1], Value::Bool(true));
        assert_eq!(arr[3], Value::Num(-12.0));
        assert_eq!(arr[4], Value::Num(350.0));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse("{oops").is_err());
        assert!(parse("{} лишнее").is_err());
        assert!(parse(r#""незакрытая"#).is_err());
    }

    #[test]
    fn parse_first_skips_prefix() {
        let v = parse_first("служебная строка\n{\"a\":1}").unwrap();
        assert_eq!(v.get("a").and_then(Value::as_f64), Some(1.0));
    }
}
