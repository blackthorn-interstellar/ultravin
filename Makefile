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

.PHONY: todo
todo:  ## Run all read-only maintenance checks without failing fast.
	@uv run --frozen --no-sync -- python -m scripts.todo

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
