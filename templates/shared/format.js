// ==== 2 画面共有: 量の表記 (ADR-0016 の機構) ==================================
// ライブトラフィックと接続ログレポートは「データ源が違うだけで扱う概念が同じ」で、利用者は
// 2 つを行き来する (FR-R)。同じ量を違う表記で見せないよう、整形はここ 1 箇所に持つ。
//
// **かつては両テンプレートに別実装があり、実際に乖離していた** — live が `1.5MB`、report が
// `1.5 MB`。丸め条件も別々に決められていた。しかも「数値と単位を分けて単位を小さく描く」という
// 同じ要求に対して、live は正規表現で、report は空白で分割していた。空白は組版の選択ではなく
// 実装の都合だった。統一先は report 側の表記 (FR-R)。
//
// 読み込みと展開の仕組みは shared/tokens.css の先頭コメントを参照 (build.rs が <script> へ
// インライン展開する)。**ページ側のスクリプトより前に置くこと** — ページ側はここで定義した
// 名前をそのまま呼ぶ。

// バイト量。`1023 B` / `1.5 KB` / `12 MB` (10 未満だけ小数 1 桁)。
// 非数・負値は `-` (ライブは確定前の値を描くため到達する。レポートでは起こらないが、
// 表記を 1 箇所にする以上ガードも共有する)。
function fmtBytes(n) {
  if (!isFinite(n) || n < 0) return "-";
  if (n < 1024) return n + " B";
  const u = ["KB", "MB", "GB", "TB"];
  let i = -1,
    v = n;
  do {
    v /= 1024;
    i++;
  } while (v >= 1024 && i < u.length - 1);
  return v.toFixed(v < 10 ? 1 : 0) + " " + u[i];
}

// 転送量タイル用: fmtBytes の結果を [数値, 単位] に割る (単位だけ小さく描くため)。
// 区切りは fmtBytes が入れる半角空白そのもの — 表記と分割を同じ 1 箇所で決める。
function splitBytes(n) {
  const s = fmtBytes(n);
  const i = s.lastIndexOf(" ");
  return i < 0 ? [s, ""] : [fmtInt(s.slice(0, i)), s.slice(i + 1)];
}

// 千区切り。**整数部だけ**に区切りを入れる (`fmtBytes` の数値部は `1.5` のように小数を
// 持ちうるため、小数部はそのまま残す)。整数に対しては `toLocaleString("en-US")` と同値。
function fmtInt(n) {
  const s = String(n),
    i = s.indexOf(".");
  const head = i < 0 ? s : s.slice(0, i),
    tail = i < 0 ? "" : s.slice(i);
  return head.replace(/\B(?=(\d{3})+(?!\d))/g, ",") + tail;
}

// 2 桁ゼロ埋め。
function pad(n) {
  return String(n).padStart(2, "0");
}

// `HH:MM:SS`。**閲覧端末のローカル時刻**で組む (ADR-0005。保存値の timestamp_ms は UTC epoch ms
// のまま不変で、`getUTC*` ではなく `get*` を使って表示だけローカル化する。DST と端末 TZ は
// ブラウザの tzdata が吸収するので、オフセット計算を自前で持たない)。
function hms(d) {
  return pad(d.getHours()) + ":" + pad(d.getMinutes()) + ":" + pad(d.getSeconds());
}
