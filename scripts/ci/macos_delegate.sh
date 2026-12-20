#!/bin/bash
set -euo pipefail

repo=$1
ollama=${2:-http://host.containers.internal:18434}

mkdir -p "$repo/src"
cd "$repo"
printf 'pub fn add() {}\n' >src/lib.rs
git init -q
git remote add origin git@github.com:you/demo.git
git add -A
git -c commit.gpgsign=false -c user.name=t -c user.email=t@example.invalid commit -qm init

nanna init
NANNA_OLLAMA_URL=$ollama nanna delegate --identity implementer --repo-path "$PWD" \
  --audit-model gemma4:e4b --patch --description "add a sub function to src/lib.rs" >../task.patch
cat ../task.patch
git apply ../task.patch
grep -F 'pub fn sub()' src/lib.rs
