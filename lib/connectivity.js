'use strict';

/**
 * 连通性探针(用用户当前输入或已存密钥,不要求先保存):
 * - LLM:先 GET /models(顺带拿模型列表),404/405 回退 1-token chat;
 * - 翻译(UApiPro):免费档 = 服务可达 + 空 text 请求(401=key 无效,400=鉴权通过),
 *   完整档 = 真实翻译 1 字符(消耗积分,结果确定)。
 * 结果同时带稳定 code(+params)供前端语言包渲染,error 为未知码时的回退文案。
 */

const LLM_TIMEOUT = 12000;
const TRANSLATE_TIMEOUT = 15000;

/**
 * 在线拉取模型列表(GET /models),不发对话请求、不耗 token。
 * 404/405 且地址不带 /v1 时自动补 /v1 重试一次:很多上游(中转站/自建代理)
 * 的模型接口在 /v1/ 前缀下,用户容易漏写这个前缀。
 */
async function fetchLlmModels({ baseUrl, apiKey }) {
  const base = String(baseUrl || '').replace(/\/+$/, '');
  if (!base) return { ok: false, code: 'missing_base_url', error: '缺少 API 地址' };
  const headers = { Authorization: `Bearer ${apiKey || ''}` };

  async function getModels(url) {
    const t0 = Date.now();
    try {
      const res = await fetch(url, { headers, signal: AbortSignal.timeout(LLM_TIMEOUT) });
      if (res.ok) {
        const body = await res.json().catch(() => null);
        const models = Array.isArray(body?.data)
          ? body.data
              .map((m) => (m && typeof m.id === 'string' ? m.id.trim() : ''))
              .filter(Boolean)
          : [];
        return { status: res.status, models, latencyMs: Date.now() - t0 };
      }
      return { status: res.status, models: null, latencyMs: Date.now() - t0 };
    } catch (err) {
      return { status: null, models: null, unreachable: err.message, latencyMs: Date.now() - t0 };
    }
  }

  const first = await getModels(`${base}/models`);
  if (first.models) return { ok: true, latencyMs: first.latencyMs, models: first.models };
  if (first.unreachable) {
    return { ok: false, code: 'unreachable', params: { message: first.unreachable }, latencyMs: first.latencyMs, error: `无法连接:${first.unreachable}` };
  }
  if (first.status === 401 || first.status === 403) {
    return { ok: false, code: 'auth_failed', params: { status: first.status }, latencyMs: first.latencyMs, error: `鉴权失败(HTTP ${first.status}):key 无效或无权限` };
  }
  if ((first.status === 404 || first.status === 405) && !base.endsWith('/v1')) {
    const retry = await getModels(`${base}/v1/models`);
    if (retry.models) return { ok: true, latencyMs: retry.latencyMs, models: retry.models };
    if (retry.unreachable) {
      return { ok: false, code: 'unreachable', params: { message: retry.unreachable }, latencyMs: retry.latencyMs, error: `无法连接:${retry.unreachable}` };
    }
    if (retry.status === 401 || retry.status === 403) {
      return { ok: false, code: 'auth_failed', params: { status: retry.status }, latencyMs: retry.latencyMs, error: `鉴权失败(HTTP ${retry.status}):key 无效或无权限` };
    }
  }
  return { ok: false, code: 'no_models', params: { status: first.status }, latencyMs: first.latencyMs, error: `服务未提供模型列表接口(HTTP ${first.status})` };
}

async function testLlm({ baseUrl, apiKey, model }) {
  const base = String(baseUrl || '').replace(/\/+$/, '');
  if (!base) return { ok: false, code: 'missing_base_url', error: '缺少 API 地址' };
  const t0 = Date.now();
  const headers = { Authorization: `Bearer ${apiKey || ''}` };

  // 1) models 列表(多数 OpenAI 兼容服务免费提供;/v1 补前缀重试在 fetchLlmModels 内)
  const modelsResult = await fetchLlmModels({ baseUrl: base, apiKey });
  if (modelsResult.ok) return { ok: true, latencyMs: Date.now() - t0, models: modelsResult.models };
  if (modelsResult.code !== 'no_models') return modelsResult;
  // no_models → 该服务不提供 /models,走 chat 探测

  // 2) 1-token chat 兜底
  try {
    const res = await fetch(`${base}/chat/completions`, {
      method: 'POST',
      headers: { ...headers, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: model || 'gpt-3.5-turbo',
        messages: [{ role: 'user', content: 'ping' }],
        max_tokens: 1,
      }),
      signal: AbortSignal.timeout(LLM_TIMEOUT),
    });
    if (res.ok) return { ok: true, latencyMs: Date.now() - t0, models: [] };
    if (res.status === 401 || res.status === 403) {
      return { ok: false, code: 'auth_failed', params: { status: res.status }, latencyMs: Date.now() - t0, error: `鉴权失败(HTTP ${res.status}):key 无效或无权限` };
    }
    const detail = (await res.text().catch(() => '')).slice(0, 200);
    return { ok: false, code: 'http_error', params: { status: res.status, detail }, latencyMs: Date.now() - t0, error: `服务返回 HTTP ${res.status}:${detail}` };
  } catch (err) {
    return { ok: false, code: 'unreachable', params: { message: err.message }, error: `无法连接:${err.message}` };
  }
}

async function testTranslate({ endpoint, apiKey, full = false, lang = 'zh', style = 'professional', context = 'technical' }) {
  const out = { reachable: false, keyAccepted: null, full: null };
  let origin;
  try {
    origin = new URL(endpoint).origin;
  } catch {
    out.code = 'bad_endpoint';
    out.params = { endpoint };
    out.error = `endpoint 配置不合法: ${endpoint}`;
    return out;
  }

  // 免费可达性探针:平台 usage 统计端点(无需鉴权)
  try {
    const r = await fetch(`${origin}/api/v1/status/usage`, { signal: AbortSignal.timeout(8000) });
    out.reachable = r.ok;
  } catch (err) {
    out.code = 'unreachable';
    out.params = { message: err.message };
    out.error = `服务不可达:${err.message}`;
    return out;
  }
  if (!out.reachable) {
    out.code = 'probe_failed';
    out.error = '服务可达性探针未通过';
    return out;
  }
  if (!apiKey) {
    out.code = 'no_key';
    out.error = '未提供 API key';
    return out;
  }

  const url = new URL(endpoint);
  url.searchParams.set('target_lang', lang);
  const headers = { 'Content-Type': 'application/json', Authorization: `Bearer ${apiKey}` };

  if (full) {
    // 真实翻译 1 字符:确定但计费
    try {
      const res = await fetch(url, {
        method: 'POST',
        headers,
        body: JSON.stringify({ text: 'hi', style, context, preserve_format: true }),
        signal: AbortSignal.timeout(TRANSLATE_TIMEOUT),
      });
      if (res.ok) {
        const body = await res.json().catch(() => null);
        const sample = body?.data?.translated_text;
        out.full = { ok: true, sample: typeof sample === 'string' ? sample.slice(0, 80) : '' };
        out.keyAccepted = true;
      } else if (res.status === 401 || res.status === 403) {
        out.keyAccepted = false;
        out.code = 'auth_failed';
        out.params = { status: res.status };
        out.full = { ok: false, code: 'auth_failed', params: { status: res.status }, error: `key 无效(HTTP ${res.status})` };
      } else {
        const detail = (await res.text().catch(() => '')).slice(0, 200);
        out.code = 'http_error';
        out.params = { status: res.status, detail };
        out.full = { ok: false, code: 'http_error', params: { status: res.status, detail }, error: `HTTP ${res.status}:${detail}` };
        out.keyAccepted = res.status !== 401;
      }
    } catch (err) {
      out.code = 'request_failed';
      out.params = { message: err.message };
      out.full = { ok: false, code: 'request_failed', params: { message: err.message }, error: err.message };
    }
    return out;
  }

  // 免费档:空 text 请求。鉴权通常先于参数校验 → 401=key 无效,400=已过鉴权
  try {
    const res = await fetch(url, {
      method: 'POST',
      headers,
      body: JSON.stringify({ text: '', style, context, preserve_format: true }),
      signal: AbortSignal.timeout(TRANSLATE_TIMEOUT),
    });
    if (res.status === 401 || res.status === 403) {
      out.keyAccepted = false;
      out.code = 'auth_failed';
      out.params = { status: res.status };
    } else {
      out.keyAccepted = true;
    }
  } catch (err) {
    out.code = 'request_failed';
    out.params = { message: err.message };
    out.error = `探测请求失败:${err.message}`;
  }
  return out;
}

module.exports = { testLlm, testTranslate, fetchLlmModels };
