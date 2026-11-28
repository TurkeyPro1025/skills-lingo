//! 连通性探针(与 Node connectivity.js 对齐):
//! - LLM:GET /models(顺带拿模型列表),404/405 回退 1-token chat;
//! - 翻译:免费档 = usage 探针 + 空 text 请求(401=key 无效,400=鉴权通过);完整档 = 真实翻译 1 字符。
//! 结果同时带稳定 code(+params)供前端语言包渲染,error 为未知码时的回退文案。

use serde_json::{json, Value};
use std::time::Instant;

const LLM_TIMEOUT_MS: u64 = 12_000;
const TRANSLATE_TIMEOUT_MS: u64 = 15_000;

/// 一次 GET /models 的探测结果(status=None 表示网络层失败)
struct ModelsProbe {
    status: Option<u16>,
    models: Option<Vec<String>>,
    err: Option<String>,
    latency_ms: u64,
}

async fn probe_models(client: &reqwest::Client, url: &str, api_key: &str) -> ModelsProbe {
    let t0 = Instant::now();
    let send = client
        .get(url)
        .header("Authorization", format!("Bearer {api_key}"))
        .timeout(std::time::Duration::from_millis(LLM_TIMEOUT_MS))
        .send()
        .await;
    match send {
        Ok(res) => {
            let status = res.status().as_u16();
            if !(200..300).contains(&status) {
                return ModelsProbe { status: Some(status), models: None, err: None, latency_ms: t0.elapsed().as_millis() as u64 };
            }
            let body: Value = res.json().await.unwrap_or(Value::Null);
            let models: Vec<String> = body
                .get("data")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|m| {
                            let id = m.get("id")?.as_str()?.trim().to_string();
                            if id.is_empty() { None } else { Some(id) }
                        })
                        .collect()
                })
                .unwrap_or_default();
            ModelsProbe { status: Some(status), models: Some(models), err: None, latency_ms: t0.elapsed().as_millis() as u64 }
        }
        Err(err) => ModelsProbe { status: None, models: None, err: Some(err.to_string()), latency_ms: t0.elapsed().as_millis() as u64 },
    }
}

fn unreachable_json(err: &str) -> Value {
    json!({ "ok": false, "code": "unreachable", "params": { "message": err }, "error": format!("无法连接:{err}") })
}

fn auth_failed_json(status: u16, latency_ms: u64) -> Value {
    json!({
        "ok": false,
        "code": "auth_failed",
        "params": { "status": status },
        "latencyMs": latency_ms,
        "error": format!("鉴权失败(HTTP {status}):key 无效或无权限"),
    })
}

/// 在线拉取模型列表(GET /models),不发对话请求。
/// 404/405 且地址不带 /v1 时自动补 /v1 重试一次(与 Node fetchLlmModels 对齐):
/// 很多上游(中转站/自建代理)的模型接口在 /v1/ 前缀下,用户容易漏写这个前缀。
pub async fn fetch_llm_models(base_url: &str, api_key: &str) -> Value {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        return json!({ "ok": false, "code": "missing_base_url", "error": "缺少 API 地址" });
    }
    let client = reqwest::Client::new();

    let first = probe_models(&client, &format!("{base}/models"), api_key).await;
    if let Some(models) = first.models {
        return json!({ "ok": true, "latencyMs": first.latency_ms, "models": models });
    }
    if let Some(err) = &first.err {
        return unreachable_json(err);
    }
    let status = first.status.unwrap_or_default();
    if status == 401 || status == 403 {
        return auth_failed_json(status, first.latency_ms);
    }
    if (status == 404 || status == 405) && !base.ends_with("/v1") {
        let retry = probe_models(&client, &format!("{base}/v1/models"), api_key).await;
        if let Some(models) = retry.models {
            return json!({ "ok": true, "latencyMs": retry.latency_ms, "models": models });
        }
        if let Some(err) = &retry.err {
            return unreachable_json(err);
        }
        let retry_status = retry.status.unwrap_or_default();
        if retry_status == 401 || retry_status == 403 {
            return auth_failed_json(retry_status, retry.latency_ms);
        }
    }
    json!({
        "ok": false,
        "code": "no_models",
        "params": { "status": status },
        "latencyMs": first.latency_ms,
        "error": format!("服务未提供模型列表接口(HTTP {status})"),
    })
}

pub async fn test_llm(base_url: &str, api_key: &str, model: &str) -> Value {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        return json!({ "ok": false, "code": "missing_base_url", "error": "缺少 API 地址" });
    }
    let t0 = Instant::now();
    let client = reqwest::Client::new();

    // 1) models 列表(多数 OpenAI 兼容服务免费提供;/v1 补前缀重试在 fetch_llm_models 内)
    let models_result = fetch_llm_models(base_url, api_key).await;
    if models_result.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        return json!({
            "ok": true,
            "latencyMs": t0.elapsed().as_millis() as u64,
            "models": models_result.get("models").cloned().unwrap_or(json!([])),
        });
    }
    let code = models_result.get("code").and_then(|v| v.as_str()).unwrap_or("");
    if code != "no_models" {
        return models_result;
    }
    // no_models → 该服务不提供 /models,走 chat 探测

    // 2) 1-token chat 兜底
    match client
        .post(format!("{base}/chat/completions"))
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .json(&json!({
            "model": if model.is_empty() { "gpt-3.5-turbo" } else { model },
            "messages": [{ "role": "user", "content": "ping" }],
            "max_tokens": 1,
        }))
        .timeout(std::time::Duration::from_millis(LLM_TIMEOUT_MS))
        .send()
        .await
    {
        Ok(res) => {
            let status = res.status().as_u16();
            if (200..300).contains(&status) {
                json!({ "ok": true, "latencyMs": t0.elapsed().as_millis() as u64, "models": [] })
            } else if status == 401 || status == 403 {
                json!({
                    "ok": false,
                    "code": "auth_failed",
                    "params": { "status": status },
                    "latencyMs": t0.elapsed().as_millis() as u64,
                    "error": format!("鉴权失败(HTTP {status}):key 无效或无权限"),
                })
            } else {
                let detail = res.text().await.unwrap_or_default();
                let detail: String = detail.chars().take(200).collect();
                json!({
                    "ok": false,
                    "code": "http_error",
                    "params": { "status": status, "detail": detail },
                    "latencyMs": t0.elapsed().as_millis() as u64,
                    "error": format!("服务返回 HTTP {status}:{detail}"),
                })
            }
        }
        Err(err) => json!({
            "ok": false,
            "code": "unreachable",
            "params": { "message": err.to_string() },
            "error": format!("无法连接:{err}"),
        }),
    }
}

pub async fn test_translate(
    endpoint: &str,
    api_key: &str,
    full: bool,
    lang: &str,
    style: &str,
    context: &str,
) -> Value {
    let mut out = json!({ "reachable": false, "keyAccepted": null, "full": null });
    let origin = match endpoint.split_once("//").map(|(scheme, rest)| {
        let host = rest.split('/').next().unwrap_or("");
        format!("{scheme}//{host}")
    }) {
        Some(o) if endpoint.starts_with("http") => o,
        _ => {
            out["code"] = json!("bad_endpoint");
            out["params"] = json!({ "endpoint": endpoint });
            out["error"] = json!(format!("endpoint 配置不合法: {endpoint}"));
            return out;
        }
    };
    let client = reqwest::Client::new();

    // 免费可达性探针
    match client
        .get(format!("{origin}/api/v1/status/usage"))
        .timeout(std::time::Duration::from_millis(8000))
        .send()
        .await
    {
        Ok(r) => {
            out["reachable"] = json!(r.status().is_success());
        }
        Err(err) => {
            out["code"] = json!("unreachable");
            out["params"] = json!({ "message": err.to_string() });
            out["error"] = json!(format!("服务不可达:{err}"));
            return out;
        }
    }
    if out["reachable"] != json!(true) {
        out["code"] = json!("probe_failed");
        out["error"] = json!("服务可达性探针未通过");
        return out;
    }
    if api_key.is_empty() {
        out["code"] = json!("no_key");
        out["error"] = json!("未提供 API key");
        return out;
    }

    let url = format!("{endpoint}?target_lang={lang}");

    if full {
        // 真实翻译 1 字符:确定但计费
        match client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {api_key}"))
            .json(&json!({ "text": "hi", "style": style, "context": context, "preserve_format": true }))
            .timeout(std::time::Duration::from_millis(TRANSLATE_TIMEOUT_MS))
            .send()
            .await
        {
            Ok(res) => {
                let status = res.status().as_u16();
                if (200..300).contains(&status) {
                    let body: Value = res.json().await.unwrap_or(Value::Null);
                    let sample = body
                        .pointer("/data/translated_text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let sample: String = sample.chars().take(80).collect();
                    out["full"] = json!({ "ok": true, "sample": sample });
                    out["keyAccepted"] = json!(true);
                } else if status == 401 || status == 403 {
                    out["keyAccepted"] = json!(false);
                    out["code"] = json!("auth_failed");
                    out["params"] = json!({ "status": status });
                    out["full"] = json!({
                        "ok": false,
                        "code": "auth_failed",
                        "params": { "status": status },
                        "error": format!("key 无效(HTTP {status})"),
                    });
                } else {
                    let detail = res.text().await.unwrap_or_default();
                    let detail: String = detail.chars().take(200).collect();
                    out["code"] = json!("http_error");
                    out["params"] = json!({ "status": status, "detail": detail });
                    out["full"] = json!({
                        "ok": false,
                        "code": "http_error",
                        "params": { "status": status, "detail": detail },
                        "error": format!("HTTP {status}:{detail}"),
                    });
                    out["keyAccepted"] = json!(status != 401);
                }
            }
            Err(err) => {
                out["code"] = json!("request_failed");
                out["params"] = json!({ "message": err.to_string() });
                out["full"] = json!({
                    "ok": false,
                    "code": "request_failed",
                    "params": { "message": err.to_string() },
                    "error": err.to_string(),
                });
            }
        }
        return out;
    }

    // 免费档:空 text 请求。鉴权通常先于参数校验 → 401=key 无效,400=已过鉴权
    match client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&json!({ "text": "", "style": style, "context": context, "preserve_format": true }))
        .timeout(std::time::Duration::from_millis(TRANSLATE_TIMEOUT_MS))
        .send()
        .await
    {
        Ok(res) => {
            let status = res.status().as_u16();
            if status == 401 || status == 403 {
                out["keyAccepted"] = json!(false);
                out["code"] = json!("auth_failed");
                out["params"] = json!({ "status": status });
            } else {
                out["keyAccepted"] = json!(true);
            }
        }
        Err(err) => {
            out["code"] = json!("request_failed");
            out["params"] = json!({ "message": err.to_string() });
            out["error"] = json!(format!("探测请求失败:{err}"));
        }
    }
    out
}
