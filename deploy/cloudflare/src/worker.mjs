import { timingSafeEqual } from "node:crypto";

const MAX_WEBHOOK_BYTES = 262_144;
const SIGNATURE_MAX_AGE_SEC = 300;
const PRO_FEATURES = [
  "shared_capsules",
  "policy_guard",
  "audit_trail",
  "workspace_fork",
  "visual_ui",
  "encrypted_sync",
];

// PKCS#8 v1 Ed25519 prefix: SEQUENCE { INT 0, SEQUENCE { OID 1.3.101.112 }, OCTET STRING(34) { OCTET STRING(32) } }
const PKCS8_V1_ED25519_PREFIX = new Uint8Array([
  0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06,
  0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
]);

// `ring::signature::Ed25519KeyPair::generate_pkcs8` emits an 83-byte PKCS#8 v2 OneAsymmetricKey
// where bytes 0..16 are `3051020101300506032b657004220420` and bytes 16..48 hold the 32-byte seed.
const PKCS8_V2_ED25519_PREFIX_HEX = "3051020101300506032b657004220420";

function hexToBytes(hex) {
  const clean = String(hex || "").trim().toLowerCase();
  if (!clean || clean.length % 2 !== 0 || !/^[0-9a-f]+$/.test(clean)) {
    throw new Error("Invalid hexadecimal string");
  }
  const out = new Uint8Array(clean.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

function bytesToHex(bytes) {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function bytesToBase64(bytes) {
  let bin = "";
  for (let i = 0; i < bytes.length; i++) {
    bin += String.fromCharCode(bytes[i]);
  }
  return btoa(bin);
}

function crc32(bytes) {
  let crc = 0xffffffff;
  for (let i = 0; i < bytes.length; i++) {
    crc ^= bytes[i];
    for (let j = 0; j < 8; j++) {
      crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
    }
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function buildSingleFileZip(filename, fileBytes) {
  const nameBytes = new TextEncoder().encode(filename);
  const crc = crc32(fileBytes);
  const size = fileBytes.length;
  const localLen = 30 + nameBytes.length + size;
  const cdLen = 46 + nameBytes.length;
  const out = new Uint8Array(localLen + cdLen + 22);
  const dv = new DataView(out.buffer);

  // Local file header
  dv.setUint32(0, 0x04034b50, true);
  dv.setUint16(4, 20, true);
  dv.setUint16(6, 0x0800, true);
  dv.setUint16(8, 0, true);
  dv.setUint16(10, 0, true);
  dv.setUint16(12, 0x0021, true);
  dv.setUint32(14, crc, true);
  dv.setUint32(18, size, true);
  dv.setUint32(22, size, true);
  dv.setUint16(26, nameBytes.length, true);
  dv.setUint16(28, 0, true);
  out.set(nameBytes, 30);
  out.set(fileBytes, 30 + nameBytes.length);

  // Central directory header
  const cdOff = localLen;
  dv.setUint32(cdOff, 0x02014b50, true);
  dv.setUint16(cdOff + 4, 20, true);
  dv.setUint16(cdOff + 6, 20, true);
  dv.setUint16(cdOff + 8, 0x0800, true);
  dv.setUint16(cdOff + 10, 0, true);
  dv.setUint16(cdOff + 12, 0, true);
  dv.setUint16(cdOff + 14, 0x0021, true);
  dv.setUint32(cdOff + 16, crc, true);
  dv.setUint32(cdOff + 20, size, true);
  dv.setUint32(cdOff + 24, size, true);
  dv.setUint16(cdOff + 28, nameBytes.length, true);
  dv.setUint16(cdOff + 30, 0, true);
  dv.setUint16(cdOff + 32, 0, true);
  dv.setUint16(cdOff + 34, 0, true);
  dv.setUint16(cdOff + 36, 0, true);
  dv.setUint32(cdOff + 38, 0, true);
  dv.setUint32(cdOff + 42, 0, true);
  out.set(nameBytes, cdOff + 46);

  // End of central directory record
  const eocdOff = cdOff + cdLen;
  dv.setUint32(eocdOff, 0x06054b50, true);
  dv.setUint16(eocdOff + 4, 0, true);
  dv.setUint16(eocdOff + 6, 0, true);
  dv.setUint16(eocdOff + 8, 1, true);
  dv.setUint16(eocdOff + 10, 1, true);
  dv.setUint32(eocdOff + 12, cdLen, true);
  dv.setUint32(eocdOff + 16, cdOff, true);
  dv.setUint16(eocdOff + 20, 0, true);
  return out;
}

function cleanSecret(val) {
  return String(val || "").trim().replace(/^["']|["']$/g, "").trim();
}

async function readBoundedBytes(request, maxBytes) {
  if (!request.body) return new Uint8Array(0);
  const reader = request.body.getReader();
  const chunks = [];
  let total = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > maxBytes) {
      await reader.cancel();
      const err = new Error("Payload too large");
      err.status = 413;
      throw err;
    }
    chunks.push(value);
  }
  const combined = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return combined;
}

async function sha256Equal(a, b) {
  const enc = new TextEncoder();
  const [ha, hb] = await Promise.all([
    crypto.subtle.digest("SHA-256", enc.encode(a)),
    crypto.subtle.digest("SHA-256", enc.encode(b)),
  ]);
  return timingSafeEqual(new Uint8Array(ha), new Uint8Array(hb));
}

async function verifyPaddleSignature(header, rawBodyBytes, rawSecret, nowSec = Math.floor(Date.now() / 1000)) {
  const secret = cleanSecret(rawSecret);
  if (!secret) return { valid: false, reason: "missing_webhook_secret" };
  if (!header) return { valid: false, reason: "missing_signature_header" };
  let tsStr = "";
  const h1List = [];
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq <= 0) continue;
    const k = part.slice(0, eq).trim();
    const v = part.slice(eq + 1).trim();
    if (k === "ts") tsStr = v;
    if (k === "h1" && v) h1List.push(v.toLowerCase());
  }
  if (!tsStr || h1List.length === 0) return { valid: false, reason: "malformed_signature_header" };
  const ts = Number(tsStr);
  if (!Number.isFinite(ts) || Math.abs(nowSec - ts) > SIGNATURE_MAX_AGE_SEC) {
    return { valid: false, reason: "timestamp_out_of_range" };
  }

  const enc = new TextEncoder();
  const prefixBytes = enc.encode(`${tsStr}:`);
  const signedBytes = new Uint8Array(prefixBytes.length + rawBodyBytes.length);
  signedBytes.set(prefixBytes, 0);
  signedBytes.set(rawBodyBytes, prefixBytes.length);

  const key = await crypto.subtle.importKey(
    "raw",
    enc.encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sigBuf = await crypto.subtle.sign("HMAC", key, signedBytes);
  const expectedHex = bytesToHex(new Uint8Array(sigBuf));

  for (const candidate of h1List) {
    if (await sha256Equal(candidate, expectedHex)) {
      return { valid: true };
    }
  }
  if (!secret.startsWith("pdl_ntfset_")) {
    return { valid: false, reason: "secret_prefix_expected_pdl_ntfset" };
  }
  return { valid: false, reason: "hmac_mismatch" };
}

function toPkcs8V1Ed25519(privKeyHex) {
  const raw = hexToBytes(cleanSecret(privKeyHex));
  if (raw.length === 48) {
    return raw;
  }
  let seed;
  if (raw.length === 83 && bytesToHex(raw.slice(0, 16)) === PKCS8_V2_ED25519_PREFIX_HEX) {
    seed = raw.slice(16, 48);
  } else if (raw.length === 32) {
    seed = raw;
  } else {
    throw new Error(`Unsupported Ed25519 private key length: ${raw.length} bytes`);
  }
  const der = new Uint8Array(48);
  der.set(PKCS8_V1_ED25519_PREFIX, 0);
  der.set(seed, 16);
  return der;
}

async function signLicensePayload(payload, privKeyHex, keyId) {
  const der = toPkcs8V1Ed25519(privKeyHex);
  let cryptoKey;
  let signAlgo = { name: "Ed25519" };
  try {
    cryptoKey = await crypto.subtle.importKey("pkcs8", der, signAlgo, false, ["sign"]);
  } catch {
    signAlgo = { name: "NODE-ED25519", namedCurve: "NODE-ED25519" };
    cryptoKey = await crypto.subtle.importKey("pkcs8", der, signAlgo, false, ["sign"]);
  }
  const canonicalBytes = new TextEncoder().encode(JSON.stringify(payload));
  const sig = await crypto.subtle.sign(signAlgo, cryptoKey, canonicalBytes);
  return {
    payload,
    key_id: (keyId || "vendor-key-1").trim(),
    signature_hex: bytesToHex(new Uint8Array(sig)),
  };
}

function sanitizeErrorDetail(msg) {
  return String(msg || "Unknown error")
    .replace(/(Bearer\s+|api-key:\s*)[A-Za-z0-9._-]+/gi, "$1[redacted]")
    .replace(/\b(pdl_[a-z0-9_]+|xkeysib-[A-Za-z0-9-]+|re_[A-Za-z0-9_]+)\b/gi, "[redacted]")
    .slice(0, 240);
}

function mapTransactionPlan(data, env, nowMs) {
  const items = Array.isArray(data?.items) ? data.items : [];
  for (const item of items) {
    const priceId = item?.price?.id || item?.price_id || "";
    const qty = Math.max(1, Number(item?.quantity || 1));
    if (env.PADDLE_PRICE_TEAM_MONTHLY && priceId === env.PADDLE_PRICE_TEAM_MONTHLY) {
      return {
        tier: "team",
        seats: qty,
        expiresAtMs: nowMs + 35 * 86_400_000,
        features: ["*"],
        planLabel: `ChronoWeave Team (${qty} seats)`,
      };
    }
    if (env.PADDLE_PRICE_PRO_MONTHLY && priceId === env.PADDLE_PRICE_PRO_MONTHLY) {
      return {
        tier: "pro",
        seats: 1,
        expiresAtMs: nowMs + 35 * 86_400_000,
        features: PRO_FEATURES,
        planLabel: "ChronoWeave Pro (Monthly)",
      };
    }
    if (env.PADDLE_PRICE_PRO_LIFETIME && priceId === env.PADDLE_PRICE_PRO_LIFETIME) {
      return {
        tier: "pro",
        seats: 1,
        expiresAtMs: null,
        features: PRO_FEATURES,
        planLabel: "ChronoWeave Pro (Lifetime)",
      };
    }
  }
  return null;
}

async function resolveBuyerEmail(data, env, fetchImpl = fetch) {
  const inlineEmail =
    data?.customer?.email ||
    data?.details?.billing_details?.email ||
    data?.custom_data?.customer_email ||
    "";
  if (inlineEmail && String(inlineEmail).trim()) {
    return String(inlineEmail).trim();
  }
  const paddleApiKey = cleanSecret(env.PADDLE_API_KEY);
  if (!data?.customer_id || !paddleApiKey) {
    return "";
  }
  const host = env.PADDLE_ENV === "sandbox" ? "sandbox-api.paddle.com" : "api.paddle.com";
  const res = await fetchImpl(`https://${host}/customers/${encodeURIComponent(data.customer_id)}`, {
    headers: {
      Authorization: `Bearer ${paddleApiKey}`,
      Accept: "application/json",
    },
  });
  if (!res.ok) {
    throw new Error(`Paddle customer lookup failed with status ${res.status}`);
  }
  const body = await res.json();
  return String(body?.data?.email || "").trim();
}

function parseFromHeader(rawFrom) {
  const trimmed = String(rawFrom || "ChronoWeave <contact@devry.online>").trim();
  const match = trimmed.match(/^(.*?)<([^>]+)>$/);
  if (match) {
    const name = match[1].trim().replace(/^"|"$/g, "") || "ChronoWeave";
    const email = match[2].trim();
    return { name, email };
  }
  return { name: "ChronoWeave", email: trimmed };
}

async function sendLicenseEmail({ env, buyerEmail, licenseJsonText, planLabel, licenseId, fetchImpl = fetch }) {
  const licenseBytes = new TextEncoder().encode(licenseJsonText);
  const encodedAttachment = bytesToBase64(licenseBytes);
  const downloadUrl = env.CW_PRO_DOWNLOAD_URL || "https://chronoweave.devry.online/#install";
  const fromHeader = env.FROM_EMAIL || "ChronoWeave <contact@devry.online>";
  const supportEmail = String(env.SUPPORT_EMAIL || "").trim();
  const includeBcc = Boolean(supportEmail && supportEmail.toLowerCase() !== buyerEmail.toLowerCase());
  const subject = `Your ${planLabel} Offline License Key (${licenseId})`;
  const textBody = [
    `Thank you for purchasing ${planLabel}!`,
    "",
    `License ID: ${licenseId}`,
    `Holder: ${buyerEmail}`,
    "",
    "1. Install ChronoWeave Pro CLI (`cw-pro`, SHA256-verified):",
    "   - Windows (PowerShell): irm https://chronoweave.devry.online/install-pro.ps1 | iex",
    "   - macOS / Linux:        curl -fsSL https://chronoweave.devry.online/install-pro.sh | sh",
    "",
    "2. Save `license.json` (attached inside `chronoweave-license.zip` when sent via Brevo, and included inline below) to your ChronoWeave Pro data folder:",
    "   - Windows: %LOCALAPPDATA%\\ChronoWeave\\pro\\license.json",
    "   - macOS:   ~/Library/Application Support/ChronoWeave/pro/license.json",
    "   - Linux:   ~/.local/share/ChronoWeave/pro/license.json",
    "",
    "3. Verify & activate locally (100% offline, zero network calls):",
    "   cw-pro license verify path/to/license.json",
    "   cw-pro license status",
    "",
    `Install & docs: ${downloadUrl}`,
    `Need help? Reply to ${supportEmail || "contact@devry.online"}.`,
    "",
    "--- BEGIN license.json ---",
    licenseJsonText.trimEnd(),
    "--- END license.json ---",
  ].join("\n");

  const brevoKey = cleanSecret(env.BREVO_API_KEY);
  if (brevoKey) {
    const zipBytes = buildSingleFileZip("license.json", licenseBytes);
    const brevoPayload = {
      sender: parseFromHeader(fromHeader),
      to: [{ email: buyerEmail }],
      ...(includeBcc ? { bcc: [{ email: supportEmail }] } : {}),
      subject,
      textContent: textBody,
      attachment: [
        {
          name: "chronoweave-license.zip",
          content: bytesToBase64(zipBytes),
        },
      ],
    };

    const res = await fetchImpl("https://api.brevo.com/v3/smtp/email", {
      method: "POST",
      headers: {
        "api-key": brevoKey,
        "Content-Type": "application/json",
        Accept: "application/json",
      },
      body: JSON.stringify(brevoPayload),
    });
    if (!res.ok) {
      const errText = await res.text();
      throw new Error(`Brevo API error ${res.status}: ${errText.slice(0, 300)}`);
    }
    return;
  }

  const resendKey = cleanSecret(env.RESEND_API_KEY);
  if (resendKey) {
    const resendPayload = {
      from: fromHeader,
      to: [buyerEmail],
      ...(includeBcc ? { bcc: [supportEmail] } : {}),
      subject,
      text: textBody,
      attachments: [
        {
          filename: "license.json",
          content: encodedAttachment,
        },
      ],
    };

    const res = await fetchImpl("https://api.resend.com/emails", {
      method: "POST",
      headers: {
        Authorization: `Bearer ${resendKey}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify(resendPayload),
    });
    if (!res.ok) {
      const errText = await res.text();
      throw new Error(`Resend API error ${res.status}: ${errText.slice(0, 300)}`);
    }
    return;
  }

  throw new Error("Missing BREVO_API_KEY or RESEND_API_KEY secret");
}

export async function handlePaddleWebhook(request, env, deps = {}) {
  const fetchImpl = deps.fetchImpl || fetch;
  const nowMs = typeof deps.nowMs === "number" ? deps.nowMs : Date.now();
  const nowSec = Math.floor(nowMs / 1000);

  let rawBodyBytes;
  try {
    rawBodyBytes = await readBoundedBytes(request, MAX_WEBHOOK_BYTES);
  } catch (err) {
    const status = err?.status || 400;
    return Response.json({ ok: false, error: err?.message || "Invalid request body" }, { status });
  }

  const sigHeader = request.headers.get("Paddle-Signature") || "";
  const sigResult = await verifyPaddleSignature(sigHeader, rawBodyBytes, env.PADDLE_WEBHOOK_SECRET, nowSec);
  if (!sigResult.valid) {
    console.error(JSON.stringify({ event: "paddle_webhook_rejected", reason: sigResult.reason }));
    return Response.json({ ok: false, error: "Invalid Paddle signature", reason: sigResult.reason }, { status: 401 });
  }

  let event;
  try {
    event = JSON.parse(new TextDecoder().decode(rawBodyBytes));
  } catch {
    return Response.json({ ok: false, error: "Malformed JSON" }, { status: 400 });
  }

  if (event?.event_type !== "transaction.completed") {
    console.log(JSON.stringify({ event: "paddle_webhook_ignored", event_type: event?.event_type || "unknown" }));
    return Response.json({ ok: true, ignored: event?.event_type || "unknown" });
  }

  const data = event.data || {};
  const mapped = mapTransactionPlan(data, env, nowMs);
  if (!mapped) {
    console.error(JSON.stringify({ event: "paddle_webhook_unmapped_price", tx_id: data.id }));
    return Response.json({ ok: false, error: "Unrecognized Paddle price ID" }, { status: 400 });
  }

  let stage = "customer_lookup";
  try {
    const buyerEmail = await resolveBuyerEmail(data, env, fetchImpl);
    if (!buyerEmail) {
      console.error(JSON.stringify({ event: "paddle_webhook_missing_email", tx_id: data.id }));
      return Response.json({ ok: false, error: "Unable to resolve customer email" }, { status: 422 });
    }

    // Exact key order matching `cw_pro_core::license::LicensePayload`
    stage = "license_sign";
    const licenseId = `cwlic-${String(data.id || nowMs.toString(16)).trim()}`;
    const licensePayload = {
      license_id: licenseId,
      holder: buyerEmail,
      tier: mapped.tier,
      seats: mapped.seats,
      issued_at_ms: nowMs,
      ...(mapped.expiresAtMs !== null ? { expires_at_ms: mapped.expiresAtMs } : {}),
      features: mapped.features,
    };

    const signedLicense = await signLicensePayload(
      licensePayload,
      env.CW_PRO_VENDOR_PRIVKEY_HEX,
      env.CW_PRO_KEY_ID || "vendor-key-1",
    );
    const licenseJsonText = `${JSON.stringify(signedLicense, null, 2)}\n`;

    stage = "email_send";
    await sendLicenseEmail({
      env,
      buyerEmail,
      licenseJsonText,
      planLabel: mapped.planLabel,
      licenseId,
      fetchImpl,
    });

    console.log(
      JSON.stringify({
        event: "paddle_license_fulfilled",
        tx_id: data.id,
        license_id: licenseId,
        tier: mapped.tier,
        seats: mapped.seats,
      }),
    );

    return Response.json({ ok: true, license_id: licenseId });
  } catch (err) {
    const wrapped = err instanceof Error ? err : new Error(String(err));
    wrapped.stage = stage;
    throw wrapped;
  }
}

export default {
  async fetch(request, env, _ctx) {
    const url = new URL(request.url);

    if (request.method === "GET" && url.pathname === "/api/health") {
      const whSecret = cleanSecret(env.PADDLE_WEBHOOK_SECRET);
      const privKeyHex = cleanSecret(env.CW_PRO_VENDOR_PRIVKEY_HEX);
      const emailProvider = cleanSecret(env.BREVO_API_KEY)
        ? "brevo"
        : cleanSecret(env.RESEND_API_KEY)
          ? "resend"
          : "none";

      let ed25519SigningOk = false;
      let ed25519Error;
      if (privKeyHex) {
        try {
          await signLicensePayload({ probe: 1 }, privKeyHex, "probe");
          ed25519SigningOk = true;
        } catch (err) {
          ed25519Error = sanitizeErrorDetail(err instanceof Error ? err.message : String(err));
        }
      }

      return Response.json({
        ok: true,
        service: "chronoweave-billing",
        env: env.PADDLE_ENV || "production",
        configured: {
          paddle_webhook_secret: Boolean(whSecret),
          paddle_webhook_secret_prefix_ok: whSecret.startsWith("pdl_ntfset_"),
          paddle_api_key: Boolean(cleanSecret(env.PADDLE_API_KEY)),
          vendor_privkey: Boolean(privKeyHex),
          ed25519_signing_ok: ed25519SigningOk,
          ...(ed25519Error ? { ed25519_error: ed25519Error } : {}),
          email_provider: emailProvider,
        },
      });
    }

    if (request.method === "POST" && url.pathname === "/api/webhooks/paddle") {
      // Sandbox checkouts are free (public test cards): never sign real licenses for them.
      if (env.PADDLE_ENV === "sandbox" && env.ALLOW_SANDBOX_FULFILLMENT !== "true") {
        console.warn(JSON.stringify({ event: "paddle_webhook_sandbox_skipped" }));
        return Response.json({ ok: true, skipped: "sandbox_fulfillment_disabled" });
      }
      try {
        return await handlePaddleWebhook(request, env);
      } catch (err) {
        const stage = err?.stage || "unknown";
        const detail = sanitizeErrorDetail(err instanceof Error ? err.message : String(err));
        console.error(
          JSON.stringify({
            event: "paddle_webhook_error",
            stage,
            error: detail,
          }),
        );
        return Response.json({ ok: false, error: "Internal fulfillment error", stage, detail }, { status: 500 });
      }
    }

    if (url.pathname.startsWith("/api/")) {
      return Response.json({ ok: false, error: "Not found" }, { status: 404 });
    }

    if (!env.ASSETS) {
      return new Response("Missing ASSETS binding", { status: 500 });
    }
    return env.ASSETS.fetch(request);
  },
};
