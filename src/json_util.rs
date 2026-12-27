#[cfg(feature = "config")]
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Рекурсивно добавляет отсутствующие ключи из `defaults` в `target`,
/// сохраняя существующие значения и любые дополнительные ключи администратора.
pub(crate) fn merge_missing_json(target: &mut Value, defaults: &Value) -> bool {
    let (Value::Object(target_map), Value::Object(default_map)) = (target, defaults) else {
        return false;
    };

    let mut changed = false;
    for (key, default_val) in default_map {
        match target_map.get_mut(key) {
            Some(existing_val) => {
                if merge_missing_json(existing_val, default_val) {
                    changed = true;
                }
            }
            None => {
                target_map.insert(key.clone(), default_val.clone());
                changed = true;
            }
        }
    }
    changed
}

/// Очищает JSONC-текст в строгий JSON:
/// - удаляет UTF-8 BOM (если присутствует);
/// - вырезает `// ...` и `/* ... */` комментарии вне строковых литералов,
///   сохраняя переводы строк `\n` для точных номеров строк в ошибках парсера;
/// - удаляет висячие запятые (trailing commas) перед `}` и `]`.
#[cfg(feature = "config")]
#[must_use]
pub fn strip_jsonc(input: &str) -> String {
    let clean = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let no_comments = strip_comments(clean.as_bytes());
    let no_trailing = strip_trailing_commas(&no_comments);
    String::from_utf8(no_trailing).unwrap_or_else(|_| clean.to_owned())
}

/// Парсит JSON или JSONC-строку (с комментариями `//`, `/* */`, UTF-8 BOM и висячими запятыми).
#[cfg(feature = "config")]
pub fn parse_jsonc<T: DeserializeOwned>(raw: &str) -> core::result::Result<T, serde_json::Error> {
    let stripped = strip_jsonc(raw);
    serde_json::from_str(&stripped)
}

#[cfg(feature = "config")]
fn strip_comments(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
            continue;
        }

        // Однострочный комментарий //
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Блочный комментарий /* ... */ (сохраняем \n ради точных номеров строк)
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut had_newline = false;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push(b'\n');
                    had_newline = true;
                }
                i += 1;
            }
            if !had_newline {
                out.push(b' ');
            }
            continue;
        }

        out.push(b);
        i += 1;
    }

    out
}

#[cfg(feature = "config")]
fn strip_trailing_commas(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
            continue;
        }

        if b == b',' {
            let mut j = i + 1;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b'}' | b']') {
                i += 1;
                continue;
            }
        }

        out.push(b);
        i += 1;
    }

    out
}

#[cfg(all(test, feature = "config"))]
mod tests {
    use super::*;

    #[test]
    fn jsonc_strips_comments_bom_and_trailing_commas_preserving_strings() {
        let raw = "\u{FEFF}{\n\
            // Top comment\n\
            \"url\": \"https://example.com//not-a-comment/*nope*/\",\n\
            \"escaped\": \"quote \\\" // still string\",\n\
            /* Multi-line\n\
               block comment */\n\
            \"list\": [1, 2, 3,],\n\
        }\n";

        let val: Value = parse_jsonc(raw).expect("valid jsonc");
        assert_eq!(
            val["url"].as_str(),
            Some("https://example.com//not-a-comment/*nope*/")
        );
        assert_eq!(val["escaped"].as_str(), Some("quote \" // still string"));
        assert_eq!(val["list"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn jsonc_preserves_line_numbers_in_errors() {
        let raw = "{\n/* line 2\nline 3 */\n\"a\": bad_token\n}";
        let err = parse_jsonc::<Value>(raw).expect_err("should fail");
        assert_eq!(err.line(), 4);
    }
}