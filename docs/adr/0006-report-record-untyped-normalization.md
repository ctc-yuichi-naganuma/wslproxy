# 0006 — レポート正規化を untyped (`serde_json::Value`) に留め、viewer を JSON スキーマの権威とする

- ステータス: 受理 (Accepted)
- 日付: 2026-06-29
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0004](0004-non-blocking-logging-pipeline.md) (非ブロッキングロギングパイプライン) / [レポート仕様](../spec/report.md)

## コンテキストと課題

ADR-0004 の設計段階のスケッチには、レポート生成側 (`report.rs`)
に typed な `struct ReportRecord { v: u32, conn_id: u64, status: Option<u16>, ... }` を置く正規化層が
描かれていた。しかし実装は struct を介さず `serde_json::Value` を `serde_json::json!{}` で直接組み、
欠落・型不一致を `str_or` / `u64_or0` 等のクロージャでアドホックに coerce する形になっている
(`report.rs::normalize_record`)。

ADR-0004 の実装のレビューで「書き手 (`logging.rs`) は強い enum (`Outcome`/`Reason`/`ConnMethod`)、読み手
(`report.rs`) は全フィールドを文字列/Value へ落とす」という非対称が指摘され、doc が typed を謳う
のに実装が untyped である食い違い (整数型のズレを含む) をどう収束させるかが課題になった。

## 検討した選択肢

1. **doc 通り `#[derive(Serialize)] struct ReportRecord` を導入**し、`normalize_record` がそれを返す。
2. **untyped 実装を意図的 descope として ADR 化**し、viewer (`templates/conn-report.html`) を JSON
   スキーマの単一権威とする。doc の `ReportRecord` 記述は設計スケッチ側に留め、実装の正は ADR + テストで
   固定する。
3. 中間案: 型は入れず、`normalize_record` の出力キー集合・各キー型・coerce 既定値を**スナップショット
   テストで機械的に固定**する。

## 決定

**選択肢 2 を主とし、選択肢 3 を併用する。** 正規化は untyped (`serde_json::Value`) のまま据え置き、
viewer を JSON スキーマの権威と位置づける。あわせて `normalize_record` の契約 (出力 16 キー・各型・
coerce 既定値・`type="connection"` 固定) を回帰固定するスナップショットテストを `report.rs` に追加した。

## 各代替案を却下した理由

- **選択肢 1 (typed struct 導入) を却下**:
  - doc 側の前提が弱い。`ReportRecord` は 現行の仕様には存在せず、公開していない設計段階の
    スケッチにしかない (しかも `Serialize` 派生指定なし・整数型が実装と不一致)。型を入れても整合させる
    正規 doc が無い。
  - viewer がすでに JSON の真のスキーマ権威で、`timestamp_ms` の number 検証・`method`/`outcome` の
    allowlist 照合・全フィールドの再 coerce を自前で行う (`templates/conn-report.html`)。Rust 側に
    二重の型定義を置く実利が薄い。
  - `json!{}` から struct serialize へ移すと `Option=None` を `null` で出すか `skip_serializing` するかで
    キーの出方が変わり、viewer の `o.status==null` 判定等に対する**新たな回帰リスク**を持ち込む。
  - enum→string の境界変換は viewer が文字列を要求する以上どこかで必ず起きる (writer の `as_str()` と
    対称)。型を足しても境界の stringify は消えない。
- **選択肢 3 単独を却下**: テストだけでは doc と実装の食い違い (typed を謳う記述) を説明できない。
  撤去/descope の背景は ADR に残すのが本リポジトリの規約 (CLAUDE.md「機構を撤去した背景は adr へ」)。
  そのため ADR (選択肢 2) を主、テスト (選択肢 3) を補強として併用する。

## 結果

- `report.rs::normalize_record` は untyped のまま。doc/実装の食い違いは本 ADR が説明する。
- スナップショットテストにより「viewer 期待キー = 実装出力キー」を機械固定し、将来 `json!{}` を触った
  ときの回帰 (キー名 typo・型変化・coerce 既定値変化) を捕捉できる。これは選択肢 1 の主目的 (キー/型の
  強制) を回帰コストなしで近似する。
- 残課題: viewer 側 allowlist と `normalize_record` 出力キーの整合は人手の規約 (片方を変えたらもう片方を
  追従) のままで、型による強制はしない。これは意図的なトレードオフ。
