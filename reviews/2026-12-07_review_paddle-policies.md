# Review: site policy pages vs Paddle website verification — 2026-12-07

Scope: `site/terms.html`, `site/privacy.html`, `site/refund.html`, pricing section of `site/index.html`.

## Already OK
- Legal entity, tax ID, address, contact email present (Terms §6, Privacy §4).
- Refund window 14 days, full refund, clear request process.
- Pricing shows product, price, currency, billing period ($129 lifetime / $15 mo / $35 seat/mo).
- Footer links to all three policies on every page.

## Must fix
1. **Terms §4 — Merchant of Record wording is vague and names a second provider.**
   "may be processed by ... (such as Paddle or Polar.sh)". Paddle expects an explicit statement.
   Replace with: "Our order process is conducted by our online reseller Paddle.com. Paddle.com is the
   Merchant of Record for all our orders. Paddle provides all customer service inquiries and handles returns."
   Remove Polar.sh from Terms, Privacy §3 and Refund.
2. **Terms — no subscription terms.** $15/mo and $35/seat/mo are recurring. Add: auto-renewal each
   billing period, how to cancel (Paddle receipt link / email), cancellation effective at end of period,
   price-change notice.
3. **Refund — confusing clause** "(or initial subscription renewal if cancelled immediately)".
   Rewrite: "within 14 days of the initial purchase or of any subscription renewal charge".

## Should fix
4. Terms §5 caps liability but sets no governing law: add "governed by the laws of Vietnam".
5. Privacy: name Paddle's privacy policy (paddle.com/legal/privacy) as governing payment data; list
   data-subject rights (access/delete) and how to exercise them via contact@devry.online.
6. Refund: "license for future updates terminates" → "the license is revoked" (Pro features stop being licensed).
7. Team "Get Team License" must lead to a working checkout or contact, not a dead link.

## Status (2026-12-07)
- Items 1–6 applied to site/*.html. Polar.sh removed everywhere.
- Item 7: Team button is a working mailto to contact@devry.online — OK, no change.
