SHELL := /bin/bash

# uv.lock's [options] exclude-newer cooldown pin is owned by the nightly bump
# lane (nightly.yaml runs `uv lock --upgrade --exclude-newer ...`). It exists
# only in the lock, not in [tool.uv], so any unfrozen local uv command
# re-resolves and strips it. Frozen keeps make targets read-only on the lock;
# use `uv add`/`uv remove`/`uv lock` directly when you mean to change it.
export UV_FROZEN := 1

init: install-uv ## Setup a dev environment for local development.
	uv sync --all-extras
	@echo -e "\nEnvironment setup! ✨ 🍰 ✨ 🐍 \n"
	@echo -e "The following commands are available to run in the Makefile\n"
	@make -s help

afu: autoformat
af: autoformat  ## Alias for `autoformat`
autoformat:  ## Run the autoformatters (Python + Rust).
	@uvx ruff@0.0.287 check --select RUF001,RUF002,RUF003 --fix --isolated .
	@uv run -- ruff check . --fix-only --unsafe-fixes
	@uv run -- ruff format .
	@cargo fmt --all

lint:  ## Run the Python and workflow linters.
	@uv run -- ruff check .
	@uv run --only-group workflow-lint -- actionlint
	@echo -e "✅ No linting errors - well done! ✨ 🍰 ✨"

typecheck: ## Run the Python type checker.
	@uv run -- ty check
	@echo -e "✅ No type errors - well done! ✨ 🍰 ✨"

rust:  ## Run Rust fmt-check, clippy, and tests.
	@cargo fmt --all -- --check
	@cargo clippy --workspace --all-targets --all-features -- -D warnings
	@cargo clippy -p ultravin --all-targets -- -D warnings  # default features: what a crates.io user compiles
	@cargo clippy -p ultravin --all-targets --no-default-features -- -D warnings  # no download, no arrow
	@cargo clippy -p ultravin --all-targets --no-default-features --features arrow -- -D warnings  # arrow without parquet: the columnar core alone
	@cargo test --workspace --exclude ultravin-py --all-features
	@echo -e "✅ Rust checks pass! ✨ 🍰 ✨"

crate-package:  ## Package + verify-build ultravin exactly as `cargo publish` would (no upload).
	@cargo package -p ultravin --allow-dirty
	@ls -l target/package/*.crate

build-dev:  ## Build the native extension into the dev venv.
	@uv run -- maturin develop --uv

build-wheel:  ## Build a release wheel into target/wheels/ (local dry-run of the release pipeline).
	@uv run -- maturin build --release --locked --out target/wheels
	@echo -e "✅ wheel(s) in target/wheels/ ✨ 🍰 ✨"

build-wheel-pgo:  ## Build a PGO-optimized release wheel for the host triple into target/wheels/.
	@set -euo pipefail; \
	host=$$(rustc -vV | sed -n 's/^host: //p'); \
	pgo_dir=$$(python3 -c 'from pathlib import Path; print((Path.cwd() / ".pgo").as_posix())'); \
	rm -rf .pgo pgo-dist target/wheels; \
	mkdir -p .pgo/raw target/wheels; \
	RUSTFLAGS="-Cprofile-generate=$$pgo_dir/raw" uv run -- maturin build --release --locked --target "$$host" --out pgo-dist; \
	python3 scripts/pgo_train.py pgo-dist/*.whl --out .pgo/merged.profdata; \
	RUSTFLAGS="-Cprofile-use=$$pgo_dir/merged.profdata" uv run -- maturin build --release --locked --target "$$host" --out target/wheels; \
	rm -rf .pgo pgo-dist
	@echo -e "✅ PGO wheel(s) in target/wheels/ ✨ 🍰 ✨"

wheel-smoke: build-wheel  ## Build a wheel then prove the installed artifact really decodes.
	@python3 scripts/wheel_smoke.py target/wheels/*.whl

test: build-dev ## Run the Python tests (builds the extension first).
	@uv run -- pytest -n auto
	@echo -e "✅ The tests pass! ✨ 🍰 ✨"

check: afu lint typecheck rust test ## Run all checks (format, lint, typecheck, rust, test).

checku: check

.PHONY: todo todo-smoke-pin todo-smoke-decode
todo-smoke-pin:
	@cmp -s vpic/manifest.json crates/ultravin/data/manifest.json
	@jq -e --slurpfile k tests/answerkey.json '.month==$$k[0].month and .dump_sha256==$$k[0].dump_sha256 and .artifact_blake3==$$k[0].artifact_blake3' vpic/manifest.json >/dev/null
	@test "$$(wc -c < crates/ultravin/data/vpic.rkyv | tr -d ' ')" = "$$(jq -r .artifact_bytes vpic/manifest.json)"

todo-smoke-decode:
	@uv run --frozen --no-sync -- ultravin decode 1HGCM82633A004352 | jq -e '.model_year==2003 and .attributes.Make=="HONDA" and (.attributes|length)>=20' >/dev/null
	@uv run --frozen --no-sync -- python -c 'import json, ultravin as u; v="1HGCM82633A004352"; assert json.loads(u.decode_json(v))==u.decode(v) and u.decode_batch([v]*2)==[u.decode(v)]*2'

define TODO_CMD
set -u
tmp=$$(mktemp -d); trap 'rm -rf "$$tmp"' EXIT; fails=0
strip_ansi() { LC_ALL=C awk '{gsub(/\033\[[0-9;?]*[ -\/]*[@-~]/,""); gsub(/\^\[\[[0-9;?]*[ -\/]*[@-~]/,""); gsub(/\357\273\277/,""); print}'; }
c() {
	local n="$$1"; shift
	if "$$@" >"$$tmp/out" 2>&1; then printf '[OK]   %s\n' "$$n"
	else fails=$$((fails+1)); printf '[FAIL] %s\n' "$$n"; strip_ansi <"$$tmp/out" | tail -n 25 | sed 's/^/  /'; fi
}
c_opt() {
	local b="$$1" n="$$2"; shift 2
	command -v "$$b" >/dev/null 2>&1 && c "$$n" "$$@" || printf '[SKIP] %s (%s not installed)\n' "$$n" "$$b"
}
gh_wf() {
	local r="$$1" b="$$2" w="$$3" j id st
	j=$$(gh run list --repo "$$r" --workflow "$$w" --branch "$$b" --limit 5 --json databaseId,status,conclusion,event,createdAt 2>"$$tmp/err") || { fails=$$((fails+1)); printf '[FAIL] gh-ci:%s\n' "$$w"; head -n 5 "$$tmp/err" | sed 's/^/  /'; return; }
	read -r id st < <(jq -r '[.[]|select(.status=="completed")][0] // empty | "\(.databaseId) \(.conclusion)"' <<<"$$j")
	[ -n "$${id:-}" ] || { printf '[SKIP] gh-ci:%s (no completed run)\n' "$$w"; return; }
	case "$$st" in success|neutral|skipped) printf '[OK]   gh-ci:%s (#%s)\n' "$$w" "$$id"; return;; esac
	fails=$$((fails+1)); printf '[FAIL] gh-ci:%s (%s #%s)\n' "$$w" "$$st" "$$id"
	gh run view "$$id" --repo "$$r" --log-failed 2>&1 | strip_ansi | LC_ALL=C awk -F'\t' '
		{ if (NF>=3) { if ($$1!=j) { j=$$1; g=0; h=""; e=0 }; b=$$3 } else b=$$0
		  sub(/^[0-9-]+T[0-9:.]+Z ?/,"",b); if (b ~ /^[[:space:]]*$$/) next
		  if (b ~ /^##\[group\]/) { g=1; if (b ~ /^##\[group\]Run /) { h=substr(b,10); e=0 }; next }
		  if (b ~ /^##\[endgroup\]/) { g=0; next }
		  if (g || b ~ /^##\[(command|debug)\]/) next
		  if (b ~ /^(Prepare (workflow|all)|Getting action|Download action|Complete job|Secret source:|Cache mode:|Worker ID:|Requested labels:|Job (defined|is about)|Waiting for|Current runner|rehash: warning:|Multiple search paths|The least common ancestor|No files were found|No artifacts will be|Evaluate and set|Cleaning up orphan|Post job cleanup)/) next
		  if (b ~ /^##\[error\]/) { if (!e && h!="") print h; print "ERROR: " substr(b,10); h=""; e=1; next }
		  print b; e=1 }' | tail -n 25 | sed 's/^/  /'
}
gh_alert() {
	local r="$$1" k="$$2" o n
	if o=$$(gh api --paginate --slurp "repos/$$r/$$k/alerts?state=open&per_page=100" 2>&1); then
		n=$$(jq '[.[] | if type=="array" then .[] else . end] | length' <<<"$$o")
		[ "$$n" -eq 0 ] && { printf '[OK]   gh-alerts:%s (0 open)\n' "$$k"; return; }
		fails=$$((fails+1)); printf '[FAIL] gh-alerts:%s (%s open)\n' "$$k" "$$n"
		jq -r '[.[] | if type=="array" then .[] else . end][:10][] | "#\(.number) [\(.security_advisory.severity // .rule.security_severity_level // .rule.severity // "high")] \(.dependency.package.name // .rule.id // .secret_type_display_name // "alert")"' <<<"$$o" | sed 's/^/  /'
	elif grep -qiE '40[34]' <<<"$$o" && grep -qiE 'disabled|not enabled|no analysis|must be enabled|advanced security' <<<"$$o"; then
		printf '[SKIP] gh-alerts:%s (disabled)\n' "$$k"
	else
		fails=$$((fails+1)); printf '[FAIL] gh-alerts:%s\n' "$$k"; printf '%s\n' "$$o" | head -n 5 | sed 's/^/  /'
	fi
}
if command -v gh >/dev/null 2>&1 && command -v jq >/dev/null 2>&1 && meta=$$(gh repo view --json nameWithOwner,defaultBranchRef 2>/dev/null); then
	repo=$$(jq -r .nameWithOwner <<<"$$meta"); branch=$$(jq -r .defaultBranchRef.name <<<"$$meta")
	for wf in answer-key.yaml ci.yaml data-refresh.yaml nightly.yaml security.yaml; do gh_wf "$$repo" "$$branch" "$$wf"; done
	for k in dependabot code-scanning secret-scanning; do gh_alert "$$repo" "$$k"; done
	c gh-prs    bash -c 'o=$$(gh pr list --repo "$$1" --state open --json number,title,headRefName); [ "$$o" = "[]" ] || { jq -r ".[]|\"#\(.number) \(.title) (\(.headRefName))\"" <<<"$$o"; false; }' _ "$$repo"
	c gh-issues bash -c 'o=$$(gh issue list --repo "$$1" --state open --json number,title); [ "$$o" = "[]" ] || { jq -r ".[]|\"#\(.number) \(.title)\"" <<<"$$o"; false; }' _ "$$repo"
else
	printf '[SKIP] gh (missing gh/jq or not authenticated)\n'
fi
c fmt-python         uv run --frozen --no-sync -- ruff format --check .
c lint               make --no-print-directory lint
c typecheck          make --no-print-directory typecheck
c rust               make --no-print-directory rust
c test-python        uv run --frozen --no-sync -- pytest -n auto --tb=short -q
c_opt cargo-audit    audit-cargo cargo audit
c_opt cargo-deny     audit-cargo-deny cargo deny check
c_opt uvx            audit-python bash -c 'uv export --frozen --all-extras --no-emit-project --format requirements-txt -o "$$1/req.txt" && uvx pip-audit -r "$$1/req.txt" --disable-pip --progress-spinner off' _ "$$tmp"
c_opt osv-scanner    audit-osv osv-scanner scan source --recursive .
c smoke-data-pin     make --no-print-directory todo-smoke-pin
c smoke-decode       make --no-print-directory todo-smoke-decode
exit "$$((fails > 0))"
endef
export TODO_CMD

todo:  ## Run all read-only maintenance checks without failing fast.
	@bash -c "$$TODO_CMD"

chart:  ## Regenerate assets/benchmark.svg from scripts/bench/results.json.
	@uv run -- python -m scripts.bench.make_chart

refresh-detect:  ## Probe NHTSA for a vPIC dump newer than the pinned month.
	@python3 scripts/refresh.py detect

refresh:  ## Integrate a new vPIC month with parity gates (usage: make refresh MONTH=YYYY_MM). Wipes + reloads the docker oracle.
	@python3 scripts/refresh.py run --month "$(MONTH)"

data:  ## Import a pinned vPIC dump into vpic/ (usage: make data DUMP=path.zip MONTH=YYYY_MM).
	@cargo run -p ultravin-build --release -- --dump "$(DUMP)" --month "$(MONTH)" --out vpic

download:  ## Download a pinned vPIC dump into downloads/ (usage: make download MONTH=YYYY_MM).
	@mkdir -p downloads
	@curl -fSL "https://vpic.nhtsa.dot.gov/Downloads/vPICList_lite_$(MONTH).plain.zip" -o "downloads/vPICList_lite_$(MONTH).plain.zip"
	@echo "downloaded downloads/vPICList_lite_$(MONTH).plain.zip"

download-bak:  ## Download the pinned vPIC MS SQL .bak (zip) into downloads/ (usage: make download-bak MONTH=YYYY_MM).
	@mkdir -p downloads
	@curl -fSL "https://vpic.nhtsa.dot.gov/Downloads/vPICList_lite_$(MONTH).bak.zip" -o "downloads/vPICList_lite_$(MONTH).bak.zip"
	@cd downloads && unzip -o "vPICList_lite_$(MONTH).bak.zip"
	@echo "downloaded + extracted downloads/VPICList_lite_$(MONTH).bak"

answerkey-build:  ## Freeze the oracle's answers for the pinned month (needs the loaded oracle).
	@uv run -- python -m scripts.parity.answerkey build --out target/answerkey/key.jsonl $(ARGS)

answerkey-fetch:  ## Download the published answer key named by tests/answerkey.json.
	@uv run -- python -m scripts.parity.answerkey fetch $(ARGS)

answerkey-verify:  ## Check ultravin against the frozen answers (no oracle needed).
	@uv run -- python -m scripts.parity.answerkey verify --key target/answerkey $(ARGS)

coverage:  ## Gate the decode path at 100% of the regions a VIN can reach.
	@uv run -- python -m scripts.coverage

coverage-update:  ## Refresh the region counts in scripts/coverage_allowances.json.
	@uv run -- python -m scripts.coverage --update

oracle-up:  ## Start the Postgres parity oracle (Docker).
	@bash scripts/oracle.sh up

oracle-load:  ## Load a dump into the oracle (usage: make oracle-load DUMP=path.zip).
	@bash scripts/oracle.sh load "$(DUMP)"

oracle-decode:  ## Decode a VIN via the oracle (usage: make oracle-decode VIN=...).
	@bash scripts/oracle.sh decode "$(VIN)"

oracle-down:  ## Stop and remove one oracle (ULTRAVIN_ORACLE_SVC, default oracle); leaves the rest of the pool up.
	@bash scripts/oracle.sh down

oracle-pool-up:  ## Start the 5-oracle parity pool (Docker).
	@bash scripts/oracle.sh pool-up

oracle-pool-load:  ## Load a dump into all 5 oracles (usage: make oracle-pool-load DUMP=path.zip).
	@bash scripts/oracle.sh pool-load "$(DUMP)"

oracle-pool-down:  ## DESTROY all 5 oracles and their data (reloading is a multi-minute oracle-pool-load).
	@bash scripts/oracle.sh pool-down

campaign-start:  ## Launch the detached comprehensive campaign (survives this session; needs the loaded 5-oracle pool).
	@uv run -- python scripts/spawn_campaign.py && sleep 2 && echo "campaign launched (detached). progress: make campaign-status"

campaign-status:  ## Show campaign progress.
	@echo "supervisor pid: $$(cat campaign/supervisor.pid 2>/dev/null || echo 'not running')"; \
	for e in systematic covfuzz; do [ -f campaign/status-$$e.json ] && echo "  $$(cat campaign/status-$$e.json)"; [ -f campaign/DONE-$$e ] && echo "  $$e: DONE"; done; \
	echo "  fails: systematic=$$(wc -l < campaign/fails-systematic.jsonl 2>/dev/null || echo 0) covfuzz=$$(wc -l < campaign/fails-covfuzz.jsonl 2>/dev/null || echo 0)"

campaign-stop:  ## Stop the campaign (supervisor + engines).
	@pkill -f campaign-supervisor.sh 2>/dev/null || true; pkill -f "scripts.parity.campaign" 2>/dev/null || true; rm -f campaign/supervisor.pid; echo "campaign stopped"

install-uv:  # Install uv if not already installed
	@if ! uv --help >/dev/null 2>&1; then \
		echo "Installing uv..."; \
		curl -LsSf https://astral.sh/uv/install.sh | sh; \
		echo -e "\033[0;32m ✔️  uv installed \033[0m"; \
	fi

# ── Security scanners (local mirrors of .github/workflows/security.yaml) ──
# CI runs the full free suite (CodeQL, Trivy, gitleaks, Semgrep, Scorecard,
# …). These targets cover what you can run without GitHub's code-scanning API.

security: security-rust security-python ## Run local SCA scanners (Rust + Python).
	@echo -e "✅ local security scanners clean ✨ 🍰 ✨"

security-rust:  ## cargo-audit + cargo-deny (installs tools via cargo if missing).
	@command -v cargo-audit >/dev/null || cargo install cargo-audit --locked
	@command -v cargo-deny >/dev/null || cargo install cargo-deny --locked
	@cargo audit
	@cargo deny check

security-python:  ## pip-audit the synced venv (incl. dev deps from the lock).
	@uv sync --frozen --all-extras
	@uv run --with pip-audit pip-audit --progress-spinner off

security-osv:  ## Google OSV-Scanner over the tree (needs `osv-scanner` on PATH).
	@command -v osv-scanner >/dev/null || { echo "install: brew install osv-scanner (or go install github.com/google/osv-scanner/v2/cmd/osv-scanner@latest)"; exit 1; }
	@osv-scanner scan source --recursive .

security-secrets:  ## gitleaks secret scan (needs `gitleaks` on PATH).
	@command -v gitleaks >/dev/null || { echo "install: brew install gitleaks"; exit 1; }
	@gitleaks git . --redact --verbose

help: ## Show this help message.
	@## https://gist.github.com/prwhite/8168133#gistcomment-1716694
	@echo -e "$$(grep -hE '^\S+:.*##' $(MAKEFILE_LIST) | sed -e 's/:.*##\s*/|/' -e 's/^\(.\+\)|\(.*\)/\\x1b[36m\1\\x1b[m|\2/' | column -c2 -t -s '|')" | sort
