# Persona Memory Middleware

[English](README.md)

Sakana Code の拡張 API を使う、任意インストールのユーザーミドルウェア (`@moruku36/persona-memory`) です。コアや CLI を変更せず、保存したペルソナ／メモを各モデルリクエストに追加します。

## できること

- `~/.sakana/persona.md` のユーザー共通プロファイルと、ワークスペース直下の `PERSONA.md` を毎回読み込みます。
- `/persona`、`/persona set <text>`、`/persona clear`、`/remember <text>`、`/forget <text>` を追加します。
- `/remember` などの明示的なコマンドは、既存のファイル編集ツールにプロジェクトの `PERSONA.md` を更新させます。現在の権限モードと承認フローがそのまま適用されます。
- 会話から自動で情報を収集しません。ユーザーが明示的に保存を依頼した場合のみ更新します。

## ビルドとインストール

公式 CLI の `sakana`、Rust、`cargo-component`、`wasm32-wasip1` が必要です。Sakana Code のリポジトリルートで実行します。コアや CLI の再ビルドは不要です。

```sh
sakana module build plugins/persona_memory/manifest.toml
sakana module check plugins/persona_memory/manifest.toml
cargo build --release --manifest-path plugins/persona_memory/manage/Cargo.toml
```

生成された `persona_memory.wasm`、`manifest.toml`、ネイティブの `persona-memory-manage` ヘルパーを、OS の設定ディレクトリにある `ai.sakana.sakanacode/wasm_middleware/persona-memory/` にコピーします（macOS: `~/Library/Application Support`、Linux: `${XDG_CONFIG_HOME:-~/.config}` の下）。配置後、`sakana module list` で読み込み状態を確認できます。壊れた／古いビルドが残っている場合は、コピー先のディレクトリを更新してから Sakana Code を再起動してください。

```sh
# macOS の例
dest="$HOME/Library/Application Support/ai.sakana.sakanacode/wasm_middleware/persona-memory"
mkdir -p "$dest"
cp plugins/persona_memory/manifest.toml plugins/persona_memory/persona_memory.wasm "$dest/"
cp plugins/persona_memory/manage/target/release/persona-memory-manage "$dest/"

# Linux の例
dest="${XDG_CONFIG_HOME:-$HOME/.config}/ai.sakana.sakanacode/wasm_middleware/persona-memory"
mkdir -p "$dest"
cp plugins/persona_memory/manifest.toml plugins/persona_memory/persona_memory.wasm "$dest/"
cp plugins/persona_memory/manage/target/release/persona-memory-manage "$dest/"
```

ユーザーミドルウェアは既定で有効です。特定のプロジェクトで止めるには、そのプロジェクトの `.sakana/config.toml` に次を追加します。

```toml
[runtime.middleware_activation.modules]
"@moruku36/persona-memory" = false
```

アンインストールするには、上記で作成した `persona-memory` ディレクトリだけを削除し、Sakana Code を再起動します。無効化の設定を追加した場合は、このモジュールの行だけを削除できます。保存したプロファイルは別ファイルなので削除されません。

## 使い方

### Sakana Code の会話内

```text
/persona
/persona set 日本語で、要点を先に短く説明する
/remember このリポジトリでは変更後にテストを実行する
/forget 変更後にテストを実行する
```

`/persona` は保存内容を表示するだけです。`/persona set`、`/remember`、`/forget` はワークスペース直下の `PERSONA.md` の該当箇所だけを編集するようエージェントに依頼します。プロジェクトファイルはバージョン管理に追加される可能性があるため、個人情報を共有したくない場合は `.gitignore` またはローカルの `.git/info/exclude` に `PERSONA.md` を追加してください。

### ユーザー共通プロファイル

ミドルウェアには読み取り権限しかありません。ユーザー共通ファイルは付属の Rust ヘルパーで編集します。

```sh
manage=plugins/persona_memory/manage/target/release/persona-memory-manage
$manage --scope global edit
$manage --scope global remember "日本語で回答する"
$manage --scope global show
$manage --scope global clear
```

プロジェクト側は `--scope project`（既定）を指定するか、会話内のスラッシュコマンドを使えます。ヘルパーをインストール先にコピーした場合、`"$dest/persona-memory-manage" ...` からも実行できます。初期テンプレートは [`PERSONA.md.example`](PERSONA.md.example) です。

## 保存先・プライバシー

- グローバル: `~/.sakana/persona.md`（スクリプトは新規作成ファイルを `0600` で保存）
- プロジェクト: `<workspace>/PERSONA.md`（Git にコミットするかはユーザーが選択）
- 各ファイルは最大 16 KiB まで読み込みます。サイズ超過やシンボリックリンクなど、通常のファイルとして読み込めない場合はスキップします。共通とプロジェクトの設定が矛盾する場合は、プロジェクト側を優先するようモデルに伝えます。
- 保存内容は各モデルリクエストに含まれ、設定中のモデル提供元へ送信されます。パスワード、API キー、認証情報、機微な個人情報は保存しないでください。`/forget` はプロファイルを編集するもので、過去の会話やログは削除しません。
- WASM のホスト側 preopen はファイル単位ではなく読み取り専用のルート単位で、ワークスペース、`~/.sakana`、`~/.agents` が対象です。この実装のコードは `PERSONA.md` と `~/.sakana/persona.md` だけを開きますが、WASI を使うミドルウェアは同じ preopen 範囲を技術的には読めます。ソースを確認した信頼できるモジュールだけをインストールしてください。このモジュールは WASI ネットワークをリンクせず、ホストの追加 LLM 呼び出し機能も使用しません。グローバル設定を変更する書き込み権限もありません。
- カスタム `SAKANA_HOME` はこのモジュールの読み取り範囲に渡されません。この拡張は標準の `~/.sakana` を参照します。

Rust ヘルパーのテストを実行する場合:

```sh
cargo test --manifest-path plugins/persona_memory/manage/Cargo.toml
```
