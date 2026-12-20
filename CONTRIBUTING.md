# コントリビューションガイド (ブランチ / コミット / PR 規約)

チーム開発の運用ルール。**コミット/PR タイトルの接頭辞を Conventional Commits で
揃える**ことで、`cliff.toml` (git-cliff) が `CHANGELOG.md` を自動生成できる状態を保つ
のが目的。ブランチ名は機械的には使われず、その接頭辞を鏡写しにするのは可読性のための
任意規約 (§2.1)。

> **大前提:** CHANGELOG を分類する唯一の正書法は、コミットメッセージ (squash 運用では
> **PR タイトル**) の接頭辞 `feat:` / `fix:` … だけ。git-cliff は**ブランチ名を読まない**
> し、このリポにはブランチ名を消費する CI / 自動化も無い。したがって本ガイドの主眼は
> **PR タイトル (= squash コミット) を Conventional Commits に保つ**こと。ブランチ接頭辞
> (§2.1) はそれを思い出すための鏡写しに過ぎず、付け間違えても CHANGELOG には影響しない。

---

## 1. 早見表 (接頭辞 ↔ CHANGELOG ↔ SemVer)

接頭辞 (`<type>:`) は `cliff.toml` の `commit_parsers` と完全に一致させる。これが
CHANGELOG 分類の唯一の正書法 (squash 運用では PR タイトルの接頭辞)。ブランチ名はこの
表を**鏡写し**にするだけで分類には使われない (§2.1)。

| コミット/PR 接頭辞 | CHANGELOG 見出し | 0.x の version bump |
| --- | --- | --- |
| `feat:` | 🚀 機能 (Features) | minor |
| `fix:` | 🐛 不具合修正 (Bug Fixes) | patch |
| `perf:` | ⚡ 性能 (Performance) | patch |
| `refactor:` | ♻️ リファクタ (Refactor) | patch |
| `rename:` | ♻️ リファクタ (Refactor) | patch |
| `docs:` | 📝 ドキュメント (Documentation) | (通常リリース不要) |
| `test:` | 🧪 テスト (Tests) | patch |
| `build:` | 📦 ビルド (Build) | patch |
| `ci:` | 🤖 CI | patch |
| `chore:` | 🧹 雑務 (Chore) | patch |

- **0.x の破壊的変更は minor**([`releasing.md`](docs/development/releasing.md))。`feat!:` や本文末尾の
  `BREAKING CHANGE:` フッタを付けたら `cargo release minor` で上げる。
- `release` / `chore(release)` は `cargo-release` が生成する。**手書きの接頭辞には
  使わない**(CHANGELOG からは除外される)。
- 上表にない接頭辞のコミットは CHANGELOG の「その他 (Other)」に落ちる。原則として
  上表のいずれかを使う。

---

## 2. ブランチ作成ルール

### 2.1 命名

ブランチ名は **§1 の型を `feat:` → `feat/` のように接頭辞へ鏡写しした任意規約**。
git-cliff も CI もブランチ名を読まないので CHANGELOG には影響しないが、PR/ブランチ
一覧の走査性と、PR タイトルを Conventional に保つ習慣づけのために揃える。

```
<type>/<短い説明>            例: feat/tray-version-dialog
<type>/<issue番号>-<説明>    例: fix/57-ipc-stale-daemon
```

- `<type>` は §1 の接頭辞 (`feat:` → `feat/`) から選ぶ。迷ったら PR の見出しになる型に
  合わせる。
- 説明は **小文字ケバブケース** (英数 + ハイフン)。日本語・空白・大文字は使わない。
- 関連 issue があれば番号を先頭に付ける (`feat/12-...`)。
- 1 ブランチ = **1 論理変更**。大きくなりそうなら分割する (§4 参照)。

良い例 / 悪い例:

| 良い | 悪い | 理由 |
| --- | --- | --- |
| `fix/ipc-stale-daemon` | `fix-bug` | type の `/` 区切りが無い / 説明が曖昧 |
| `feat/auto-nat-wait` | `feature/AutoNATWait` | type が表外 / キャメルケース |
| `docs/branching-rules` | `yamada/wip` | type ではなく人名 / 内容不明 |

### 2.2 派生元・取り込み先 (ブランチ戦略: GitHub Flow)

- 本リポジトリは **GitHub Flow** を採る。**`develop` は設けない。**
- すべて `main` から切り、`main` へ PR で戻す。
- `main` への直接 push はしない。

> **なぜ `develop` が無いのか:** リリース境界は `v*` タグが持つ (§6)。`main` は
> タグ間で複数の `feat:` / `fix:` を貯める統合ブランチを兼ね、配布 zip は常にタグの
> スナップショットから作る。中間統合ブランチを足しても同じ境界を二重に引くだけで、
> タグ起点の自動リリース (タグを打たない限り何も配布されない) なら `main` に未リリースコミットがあっても誰も困らない。
>
> 将来 `develop` (または安定化用の短命 `release/x.y`) を足すのは、「**出荷済み版に
> hotfix を当て続けつつ `main` で長期間の危険な変更を並行する**」必要が出たときだけ。
> 後付けは容易なので、その条件に当たるまでは層を増やさない。

### 2.3 分岐元を最新化してから切る (worktree 含む)

ブランチ / worktree を切る前に、必ずローカル `main` を `origin/main` へ同期する。
分岐元が古いと、その間に `main` へ入った PR を**取り込まないまま**開発が進み、
後追いマージで手動コンフリクト解消が要る。

- 分岐元は **ローカル `main` ではなく `origin/main` を明示**する。ローカルの
  同期忘れがあってもリモート最新から確実に切れる。

```bash
git fetch origin
# 通常ブランチ
git switch -c <type>/<説明> origin/main
# worktree
git worktree add <path> -b <type>/<説明> origin/main
```

- 長命ブランチ (大規模リファクタ等。§4.2 の merge commit 対象) は、作業中も
  定期的に `origin/main` を取り込む (`git fetch` → `git merge origin/main`)。
  溜めるほどコンフリクト範囲が広がる。本リポは squash merge で `main` が線形なので
  取り込みは素直に効く。
- コンフリクトを手動解消したら、解消後に §7 の PR 前チェックを必ず通し、**取り込んだ
  側 (相手 PR) の追加関数・テストが消えていないか**を確認する (テスト件数が減って
  いないかが手掛かり)。

---

## 3. コミットメッセージ規約 (Conventional Commits)

```
<type>: <subject>

[任意の本文]

[任意のフッタ: BREAKING CHANGE: ... / Refs #12]
```

- **接頭辞 (`<type>:`) は英語必須**。subject は**日本語で良い** (既存履歴と同じ)。
  - 例: `feat: タスクトレイに「バージョン情報」メニューを追加`
- scope は任意 (`feat(tray): ...`)。付けても CHANGELOG の分類は接頭辞で決まる。
- 破壊的変更は `feat!:` または本文に `BREAKING CHANGE:` を書く。

ブランチ内の**途中コミットの粒度は自由**(squash で 1 行に集約されるため。§4)。
ただし merge commit / rebase で取り込む場合は 1 コミット 1 つが CHANGELOG 行になる
ので、各コミットを上表の接頭辞付き・単独ビルド可能にする。

---

## 4. マージ戦略 (squash 既定のハイブリッド)

リリースノートは `main` の各コミットから git-cliff が生成する。これを軸に決める。

### 4.1 既定: squash merge

- 通常の PR は **squash merge**。PR を 1 コミットに集約して `main` へ載せる。
- **squash コミットメッセージ = PR タイトル**になるので、**PR タイトルを
  Conventional Commits 準拠にする** (§3 の形式)。これが CHANGELOG の 1 行になる。
  - 例: PR タイトル `fix: CONNECT のアイドルタイムアウトが効かない` → CHANGELOG の
    「🐛 不具合修正」に 1 行。
- GitHub が squash 時に PR 番号 `(#12)` をタイトル末尾へ付ける。`cliff.toml` の
  `commit_preprocessors` がこれを PR へのリンクに変換する。
- **1 PR = 1 論理変更**に保つ (これが squash を機能させる前提)。目安 200〜300 行。
  超えそうなら PR を分割する。

### 4.2 例外: merge commit (`--no-ff`)

- 本当に大きく、複数の論理単位を含む PR (大規模リファクタ等) だけ **merge commit**
  を許可する。各コミットが個別に revert / bisect できる粒度を残すため。
- この場合、**各コミットを §3 準拠 + 単独ビルド可能**にする。各コミットがそのまま
  CHANGELOG の 1 行になる。マージコミット自体は `cliff.toml` が除外する。

### 4.3 rebase merge は使わない

- PR 境界が消え、git-cliff 的にも中間コミットを `main` にばら撒くだけで利点が薄い。
  GitHub 設定で無効化する (§5)。

---

## 5. GitHub リポジトリ設定 (Pull Requests)

`Settings → General → Pull Requests`:

- ✅ Allow squash merging — **既定にする**。
  - squash commit message は **「Pull request title and description」**(または
    「Pull request title」) に設定 → `(#12)` 付きタイトルがコミットになる。
- ✅ Allow merge commits — §4.2 の例外用に残す。
- ⬜ Allow rebase merging — **オフ**(§4.3)。
- ✅ Automatically delete head branches — マージ済みブランチを自動削除。

---

## 6. リリースのタイミングと CHANGELOG

### 6.1 いつ・誰がリリースを切るか

- **リリース境界 = `v*` タグ。** ブランチではなくタグが「ここまでを配布した」を
  表す (§2.2)。`main` に出荷可能な束が積まれ、**配布 zip を切ると判断した時点**が
  1 リリース。コミットごとには上げない (粒度は
  [`releasing.md`](docs/development/releasing.md)「いつ上げるか」)。
- **誰が:** メンテナ 1 名が `main` 上で `cargo release` を実行する。複数人が同時に
  切らない。実行直前に `git pull` で `main` を最新化してから回す。
- **bump 種別:** §1 の表で決める。新機能を含めば minor、修正のみなら patch。
  **0.x の破壊的変更も minor** (`feat!:` / `BREAKING CHANGE:` を含むとき)。1.0.0 は
  「外部へ正式配布」の初回宣言 ([`releasing.md`](docs/development/releasing.md))。

### 6.2 CHANGELOG は手で書かない

- `cargo release <patch|minor|major> --execute` が `main` 上で git-cliff を回して
  `CHANGELOG.md` を再生成し、`release: v<version>` コミット + `v<version>` タグを
  作る (手順は [`releasing.md`](docs/development/releasing.md))。push と zip 化は手動。
- だからこそ §1〜§4 を守ることが**そのまま整ったリリースノート**になる。
- 未リリース分のプレビュー: `git cliff --unreleased`

---

## 7. PR 提出前チェック

```powershell
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build
```

- `fmt` / `test` / `clippy` は CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) と
  **同一コマンド**。ここを CI からずらさない ([docs/development/testing.md](docs/development/testing.md) が正)。
- `cargo build` は **debug プロファイル**で、配布バイナリ (`wslproxy.exe`) が
  生成されることの確認。CI は同じ確認を **release** で行う (`cargo build --release --bins`)。
  release 固有のコンパイル / リンク失敗は手元では出ないので、そこは CI に委ねる (ローカルで
  release まで通したいときは `cargo build --release --bins`)。

- 分岐元が `origin/main` の最新か (§2.3)。長命ブランチは `main` 追随済みか。
- 仕様に関わる変更は先に [仕様 (docs/spec/)](docs/spec/README.md) を更新する。
- 自動テストできない挙動 (常駐 / トレイ / IPC / WSL ネットワーク / Netskope) は
  手動検証の内容と環境前提を PR に記録する ([docs/development/testing.md](docs/development/testing.md))。
