use reqwest::blocking::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;

const MAX_TRANSLATE_CHARS: usize = 32_000;
const CHUNK_MAX_CHARS: usize = 3_200;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OcrTranslationResult {
    pub(crate) translated_text: String,
    pub(crate) source_lang: String,
    pub(crate) target_lang: String,
    pub(crate) provider: String,
}

pub(crate) fn translate_text(
    text: String,
    target_lang: Option<String>,
) -> Result<OcrTranslationResult, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("没有可翻译的文本".to_string());
    }
    if trimmed.chars().count() > MAX_TRANSLATE_CHARS {
        return Err(format!("单次翻译文本不能超过 {MAX_TRANSLATE_CHARS} 个字符"));
    }

    let requested = target_lang.unwrap_or_else(|| "auto".to_string());
    let resolved_target = resolve_target_language(trimmed, &requested)?;

    let mut errors = Vec::new();

    match translate_via_google_clients5(trimmed, &resolved_target) {
        Ok((translated_text, source_lang)) => {
            return Ok(OcrTranslationResult {
                translated_text,
                source_lang,
                target_lang: resolved_target,
                provider: "google-gtx".to_string(),
            });
        }
        Err(error) => errors.push(format!("Google: {error}")),
    }

    match translate_via_local_openai(trimmed, &resolved_target) {
        Ok(translated_text) => {
            return Ok(OcrTranslationResult {
                translated_text,
                source_lang: "auto".to_string(),
                target_lang: resolved_target,
                provider: "local-llm".to_string(),
            });
        }
        Err(error) => errors.push(format!("LocalLLM: {error}")),
    }

    match translate_via_mymemory(trimmed, &resolved_target) {
        Ok((translated_text, source_lang)) => {
            return Ok(OcrTranslationResult {
                translated_text,
                source_lang,
                target_lang: resolved_target,
                provider: "mymemory".to_string(),
            });
        }
        Err(error) => errors.push(format!("MyMemory: {error}")),
    }

    Err(format!("翻译失败（{}）", errors.join("；")))
}

pub(crate) fn resolve_target_language(text: &str, requested: &str) -> Result<String, String> {
    let code = requested.trim();
    match code {
        "" | "auto" => {
            if is_predominantly_chinese(text) {
                Ok("en".to_string())
            } else {
                Ok("zh-CN".to_string())
            }
        }
        "zh-CN" | "zh-TW" | "en" | "ja" | "ko" | "fr" | "de" | "es" | "ru" => Ok(code.to_string()),
        _ => Err(format!("不支持的目标语言：{code}")),
    }
}

fn is_predominantly_chinese(text: &str) -> bool {
    let mut han = 0_usize;
    let mut kana_or_hangul = 0_usize;
    let mut alpha = 0_usize;

    for ch in text.chars() {
        let code = ch as u32;
        if matches!(code, 0x3040..=0x30FF | 0x31F0..=0x31FF | 0xAC00..=0xD7AF | 0x1100..=0x11FF) {
            kana_or_hangul += 1;
        } else if matches!(code, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF) {
            han += 1;
        } else if ch.is_alphabetic() {
            alpha += 1;
        }
    }

    if kana_or_hangul > 0 && kana_or_hangul * 4 >= han.max(1) {
        return false;
    }
    han > 0 && han * 3 >= alpha
}

fn split_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_len = 0_usize;

    for line in text.split('\n') {
        let line_len = line.chars().count();
        if current_len > 0 && current_len + 1 + line_len > max_chars {
            chunks.push(std::mem::take(&mut current));
            current_len = 0;
        }

        if line_len > max_chars {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                current_len = 0;
            }
            let mut slice = String::new();
            let mut slice_len = 0_usize;
            for ch in line.chars() {
                slice.push(ch);
                slice_len += 1;
                if slice_len >= max_chars {
                    chunks.push(std::mem::take(&mut slice));
                    slice_len = 0;
                }
            }
            if !slice.is_empty() {
                current = slice;
                current_len = slice_len;
            }
        } else {
            if !current.is_empty() {
                current.push('\n');
                current_len += 1;
            }
            current.push_str(line);
            current_len += line_len;
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn translate_via_google_clients5(text: &str, target_lang: &str) -> Result<(String, String), String> {
    let client = Client::builder()
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36")
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|error| error.to_string())?;

    let url = format!(
        "https://clients5.google.com/translate_a/t?client=dict-chrome-ex&sl=auto&tl={target_lang}"
    );
    let chunks = split_chunks(text, CHUNK_MAX_CHARS);
    let mut outputs = Vec::with_capacity(chunks.len());
    let mut detected_lang = String::from("auto");

    for chunk in chunks {
        let body = format!("q={}", url_encode(&chunk));
        let response = client
            .post(&url)
            .header(
                "Content-Type",
                "application/x-www-form-urlencoded;charset=UTF-8",
            )
            .body(body)
            .send()
            .map_err(|error| error.to_string())?;

        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }

        let payload: Value = response.json().map_err(|error| error.to_string())?;
        let (translated, source) = parse_clients5_payload(&payload)?;
        if detected_lang == "auto" && !source.is_empty() {
            detected_lang = source;
        }
        outputs.push(translated);
    }

    Ok((outputs.join("\n"), detected_lang))
}

fn parse_clients5_payload(payload: &Value) -> Result<(String, String), String> {
    let Some(items) = payload.as_array() else {
        return Err("无效的翻译响应格式".to_string());
    };
    let Some(first) = items.first() else {
        return Err("翻译响应为空".to_string());
    };

    if let Some(text) = first.as_str() {
        return Ok((text.to_string(), "auto".to_string()));
    }

    if let Some(pair) = first.as_array() {
        let mut combined = String::new();
        let mut detected = String::from("auto");
        for entry in items {
            if let Some(arr) = entry.as_array() {
                if let Some(segment) = arr.first().and_then(Value::as_str) {
                    combined.push_str(segment);
                }
                if detected == "auto" {
                    if let Some(lang) = arr.get(1).and_then(Value::as_str) {
                        detected = lang.to_string();
                    }
                }
            }
        }
        if !combined.is_empty() {
            return Ok((combined, detected));
        }
        if let Some(segment) = pair.first().and_then(Value::as_str) {
            let source = pair
                .get(1)
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .to_string();
            return Ok((segment.to_string(), source));
        }
    }

    Err("无法解析翻译结果".to_string())
}

fn translate_via_local_openai(text: &str, target_lang: &str) -> Result<String, String> {
    let base_url = std::env::var("IPASTEX_TRANSLATE_OPENAI_URL")
        .ok()
        .map(|val| val.trim().trim_end_matches('/').to_string())
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:11435/v1".to_string());

    let client = Client::builder()
        .connect_timeout(Duration::from_millis(1200))
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|error| error.to_string())?;

    let models_resp: Value = client
        .get(format!("{base_url}/models"))
        .send()
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .map_err(|error| error.to_string())?;

    let model_id = models_resp
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| "本地模型列表为空".to_string())?;

    let lang_name = match target_lang {
        "zh-CN" => "Simplified Chinese (简体中文)",
        "zh-TW" => "Traditional Chinese (繁體中文)",
        "en" => "English",
        "ja" => "Japanese (日本語)",
        "ko" => "Korean (한국어)",
        "fr" => "French",
        "de" => "German",
        "es" => "Spanish",
        "ru" => "Russian",
        other => other,
    };

    let body = json!({
        "model": model_id,
        "temperature": 0.1,
        "messages": [
            {
                "role": "system",
                "content": format!("You are a precise OCR text translator. Translate the user's text into {lang_name}. Preserve line breaks, code identifiers, and numbers accurately. Output ONLY the translated text without explanations or markdown wrappers.")
            },
            {
                "role": "user",
                "content": text
            }
        ]
    });

    let chat_resp: Value = client
        .post(format!("{base_url}/chat/completions"))
        .json(&body)
        .send()
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .map_err(|error| error.to_string())?;

    chat_resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|msg| msg.get("content"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "本地模型未返回译文".to_string())
}

fn translate_via_mymemory(text: &str, target_lang: &str) -> Result<(String, String), String> {
    let source_guess = if is_predominantly_chinese(text) {
        "zh-CN"
    } else {
        "en"
    };
    if source_guess == target_lang {
        return Err("源语言与目标语言相同".to_string());
    }

    let client = Client::builder()
        .user_agent("Mozilla/5.0")
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;

    let chunks = split_chunks(text, 450);
    let mut outputs = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let url = format!(
            "https://api.mymemory.translated.net/get?q={}&langpair={}|{}",
            url_encode(&chunk),
            source_guess,
            target_lang
        );
        let payload: Value = client
            .get(&url)
            .send()
            .map_err(|error| error.to_string())?
            .error_for_status()
            .map_err(|error| error.to_string())?
            .json()
            .map_err(|error| error.to_string())?;

        let translated = payload
            .get("responseData")
            .and_then(|data| data.get("translatedText"))
            .and_then(Value::as_str)
            .filter(|val| !val.trim().is_empty())
            .ok_or_else(|| "MyMemory 未返回有效译文".to_string())?;
        outputs.push(translated.to_string());
    }

    Ok((outputs.join("\n"), source_guess.to_string()))
}

fn url_encode(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len() * 2);
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char);
            }
            b' ' => encoded.push_str("%20"),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_target_language_detects_chinese_vs_foreign_scripts() {
        assert_eq!(
            resolve_target_language("Capture a region or scroll", "auto").unwrap(),
            "zh-CN"
        );
        assert_eq!(
            resolve_target_language("这是一个跨平台剪贴板与截图管理工具", "auto").unwrap(),
            "en"
        );
        assert_eq!(
            resolve_target_language("スクリーンショットを撮影してテキストを抽出する", "auto")
                .unwrap(),
            "zh-CN"
        );
        assert_eq!(
            resolve_target_language("스크린샷에서 텍스트 추출", "auto").unwrap(),
            "zh-CN"
        );
        assert_eq!(resolve_target_language("Hello", "ja").unwrap(), "ja");
    }

    #[test]
    fn parses_clients5_nested_and_flat_payloads() {
        let nested = serde_json::from_str::<Value>(r#"[["屏幕截图\n第二行","en"]]"#).unwrap();
        assert_eq!(
            parse_clients5_payload(&nested).unwrap(),
            ("屏幕截图\n第二行".to_string(), "en".to_string())
        );

        let flat = serde_json::from_str::<Value>(r#"["屏幕截图"]"#).unwrap();
        assert_eq!(
            parse_clients5_payload(&flat).unwrap(),
            ("屏幕截图".to_string(), "auto".to_string())
        );
    }

    #[test]
    fn split_chunks_preserves_lines_under_budget() {
        let input = "line1\nline2\nline3";
        let chunks = split_chunks(input, 11);
        assert_eq!(chunks, vec!["line1\nline2", "line3"]);
    }
}
