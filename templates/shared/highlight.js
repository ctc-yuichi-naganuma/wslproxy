// ==== 2 画面共有: 検索ヒットの走査 (ADR-0016 の機構) ==========================
// テキストフィルター (FR-D4 ⑧) と検索 (FR-R3) は、どちらも「一致箇所を行/セルの中で塗る」。
// **どこが一致か**の規約は 2 画面で同一なので、走査はここ 1 箇所に持つ。
//
// **塗り方は共有しない。** ライブはテキストノードと `<mark>` 要素を組み立てて `innerHTML` を
// 一切使わず、レポートはセルを HTML 文字列で組む都合上エスケープ済みの文字列を返す。媒体が
// 違うだけで、どちらも同じ範囲を塗る — その「同じ範囲」をここが決める。
//
// **塗る対象のフィールドも共有しない。** live は dest/ua/reason/error、report はそれに
// src_process/dns_error_kind が加わる (持っているデータが違う)。フィールドの選定は各画面の
// 責務で、SPEC の FR-D4 ⑧ / FR-R3 がそれぞれ定めている。

// `raw` の中で `q` (小文字化済み) に一致する範囲を、出現順に `[start, end)` で返す。
// 判定だけ小文字化し、呼び出し側は `raw` から切り出すので**原文の大文字小文字が保たれる**。
// `q` が空なら空配列 (= 塗らない)。
function hlRanges(raw, q) {
  if (!q) return [];
  const low = raw.toLowerCase();
  const out = [];
  let at = low.indexOf(q);
  while (at >= 0) {
    const end = at + q.length;
    out.push([at, end]);
    at = low.indexOf(q, end);
  }
  return out;
}
