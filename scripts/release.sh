#!/usr/bin/env bash
# Релиз mMail: поднять версию, закоммитить, поставить тег vX.Y.Z и запушить.
# GitHub Actions (.github/workflows/release.yml) соберёт .deb и опубликует Release.
# Запускать на чистом рабочем дереве (изменения уже закоммичены):
#   scripts/release.sh 0.1.24 "0.1.24: что изменилось"
set -euo pipefail

version=${1:?Укажите версию X.Y.Z}
message=${2:?Укажите сообщение коммита}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Версия должна быть в формате X.Y.Z" >&2; exit 1; }

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

if ! git diff --quiet || ! git diff --cached --quiet; then
  echo "Есть незакоммиченные изменения — сначала закоммитьте их" >&2
  exit 1
fi
if git rev-parse -q --verify "refs/tags/v$version" >/dev/null; then
  echo "Тег v$version уже существует" >&2
  exit 1
fi

VERSION=$version node - <<'NODE'
const fs = require('fs');
const version = process.env.VERSION;

function editJson(path, change) {
  const data = JSON.parse(fs.readFileSync(path, 'utf8'));
  change(data);
  fs.writeFileSync(path, JSON.stringify(data, null, 2) + '\n');
}

editJson('package.json', (data) => { data.version = version; });
editJson('package-lock.json', (data) => {
  data.version = version;
  if (data.packages && data.packages['']) data.packages[''].version = version;
});
editJson('src-tauri/tauri.conf.json', (data) => { data.version = version; });

let cargo = fs.readFileSync('src-tauri/Cargo.toml', 'utf8');
cargo = cargo.replace(/^(\[package\][\s\S]*?^version\s*=\s*")[^"]+(")/m, `$1${version}$2`);
fs.writeFileSync('src-tauri/Cargo.toml', cargo);

let lock = fs.readFileSync('src-tauri/Cargo.lock', 'utf8');
lock = lock.replace(/(\[\[package\]\]\nname = "mmail"\nversion = ")[^"]+(")/, `$1${version}$2`);
fs.writeFileSync('src-tauri/Cargo.lock', lock);

let security = fs.readFileSync('SECURITY.md', 'utf8');
security = security.replace(/Текущая ветка — `[^`]+`/, `Текущая ветка — \`${version}\``);
fs.writeFileSync('SECURITY.md', security);
NODE

git add package.json package-lock.json src-tauri/tauri.conf.json src-tauri/Cargo.toml src-tauri/Cargo.lock SECURITY.md
git commit -m "$message"
git tag -a "v$version" -m "mMail $version"
git push origin HEAD "v$version"
echo "Тег v$version отправлен — релиз соберётся в GitHub Actions."
