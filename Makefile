-include .env
export

RUN_DIR := _running
PID_DIR := $(RUN_DIR)/pids
LOG_DIR := $(RUN_DIR)/logs
PID_FILE := $(PID_DIR)/pyn.pid
LOG_FILE := $(LOG_DIR)/pyn.log

.PHONY: dev demo docs-check boundary-check upgrade-check oracle-text-check dev-image-test ci-scope-test test-modules-check helm-check openapi cli-docs help build run start stop restart status test test-live e2e docker-build docker-build-cli fmt fmt-check clippy lint check check-fast release release-skip-tests release-publish release-all release-test install-test release-smoke quickstart-smoke bench-transfer clean

help:
	@echo "pyn — local dev commands"
	@echo ""
	@echo "  make build         build the project"
	@echo "  make run           run the server in the foreground (reads .env)"
	@echo "  make dev           build, start a demo server in the background, seed it, print URL and sign-ins"
	@echo "  make demo          seed a running demo server (users, repositories, files, locks)"
	@echo "  make start         run in the background (pid/log under $(RUN_DIR)/)"
	@echo "  make stop          stop what 'make start' started"
	@echo "  make restart       stop, then start"
	@echo "  make status        report whether the background process is running"
	@echo "  make test          run the test suite"
	@echo "  make test-live     also run tests gated on real infra (Postgres)"
	@echo "  make e2e           end-to-end suite: real pyn and pyn-server binaries on temporary repositories"
	@echo "  make docker-build  build the pyn-core server image locally (nothing is pushed)"
	@echo "  make docker-build-cli  build the CLI image locally"
	@echo "  make fmt           auto-format"
	@echo "  make fmt-check     format check, no writes"
	@echo "  make lint          clippy + docs check + public-boundary and oracle-text checks"
	@echo "  make boundary-check  fail on private references, secrets, or a git spawn in runtime source"
	@echo "  make oracle-text-check  fail on tests that compare git's message text or branch on its version"
	@echo "  make dev-image-test  test the dev image naming and pruning script"
	@echo "  make ci-scope-test   test which pull requests skip the code jobs of CI"
	@echo "  make test-modules-check  fail on a tests/*.rs file its crate's one test binary (tests/it.rs) leaves out"
	@echo "  make helm-check    lint and render the Helm chart and validate it with kubeconform (needs helm, kubeconform)"
	@echo "  make openapi       regenerate docs/generated/openapi.json"
	@echo "  make cli-docs      regenerate the CLI reference in docs/cli/"
	@echo "  make check-fast    fmt-check + lint + test: the quick local gate"
	@echo "  make check         check-fast + the release and install script tests: the full gate CI and releases run"
	@echo "  make release       run the checks, bump the version on a release branch and open the pull request"
	@echo "  make release-skip-tests  same as release without the checks"
	@echo "  make release-publish  tag the merged release commit on main and push the tag"
	@echo "  make release-all VER=x.y.z WEB_VER=x.y.z  release pyn (VER) and/or the sibling pyn-web (WEB_VER), each on its own version (publishes tags)"
	@echo "  make release-test  test the release scripts against a throwaway repository"
	@echo "  make install-test  test scripts/install.sh, check-env.sh and the bucket backup scripts against stubbed tools and the Compose files (offline)"
	@echo "  make release-smoke VER=x.y.z [WEB_VER=x.y.z]  run the published images through deploy/docker-compose.yml (needs docker; SMOKE_PYN=path/to/pyn adds the quickstart)"
	@echo "  make quickstart-smoke  run docs/quickstart.md's commands as two users against a pyn-server built from this tree"
	@echo "  make bench-transfer  clone and push of many small files and of large binaries, pyn against git (SMALL, LARGE, LARGE_MB)"
	@echo "  make clean         remove build artifacts and PID/log files"

build:
	cargo build --workspace

# A development server may run without a database; content beside a configured one is never put in memory unasked.
run: export PYN_DATABASE_ALLOW_IN_MEMORY ?= true
ifeq ($(PYN_DATABASE_URL),)
run: export PYN_DATA_ALLOW_IN_MEMORY ?= true
endif
run:
	cargo run -p pyn-server

# PID-file background run; only `run` is per-stack.
start:
	@mkdir -p $(PID_DIR) $(LOG_DIR)
	@if [ -f $(PID_FILE) ] && kill -0 "$$(cat $(PID_FILE))" 2>/dev/null; then \
		echo "already running (pid $$(cat $(PID_FILE)))"; \
	else \
		( $(MAKE) run > $(LOG_FILE) 2>&1 & echo $$! > $(PID_FILE) ); \
		sleep 1; \
		echo "started (pid $$(cat $(PID_FILE))), logs: $(LOG_FILE)"; \
	fi

stop:
	@if [ -f $(PID_FILE) ] && kill -0 "$$(cat $(PID_FILE))" 2>/dev/null; then \
		kill "$$(cat $(PID_FILE))"; \
		rm -f $(PID_FILE); \
		echo "stopped"; \
	else \
		echo "not running"; \
		rm -f $(PID_FILE); \
	fi

restart: stop start

status:
	@if [ -f $(PID_FILE) ] && kill -0 "$$(cat $(PID_FILE))" 2>/dev/null; then \
		echo "running (pid $$(cat $(PID_FILE)))"; \
	else \
		echo "not running"; \
	fi

# nextest runs tests in parallel (and skips doctests); NEXTEST_ARGS adds options such as a partition. Plain cargo test is the fallback.
# A workspace run builds pyn-server itself, so the end-to-end tests skip their own build of it.
test test-live: export E2E_SERVER_PREBUILT = 1
# The test database may be on another machine whose certificate is not verified.
test-live: export PYN_DATABASE_ALLOW_UNVERIFIED = true
test:
	@if cargo nextest --version >/dev/null 2>&1; then \
		cargo nextest run --workspace $(NEXTEST_ARGS) && cargo test --workspace --doc; \
	else cargo test --workspace; fi

test-live:
	@if cargo nextest --version >/dev/null 2>&1; then \
		cargo nextest run --workspace --run-ignored only && cargo test --workspace --doc -- --ignored; \
	else cargo test --workspace -- --ignored; fi

DOCKER_TAG ?= local
docker-build:
	docker build --target server --build-arg VERSION=$(DOCKER_TAG) --build-arg REVISION=$$(git rev-parse --short HEAD) -t pyn-core:$(DOCKER_TAG) .

docker-build-cli:
	docker build --target cli -t pyn-cli:$(DOCKER_TAG) .

e2e:
	cargo test -p pyn-vcs --test it -- e2e:: e2e_second:: e2e_day_one::

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

lint: clippy
	python3 scripts/check_docs.py
	python3 scripts/check_public_boundary.py
	python3 scripts/check_migrations.py
	python3 scripts/check_api_break.py
	cd scripts && python3 -m unittest test_check_migrations test_check_api_break
	python3 scripts/check_oracle_text.py
	python3 scripts/test_check_oracle_text.py
	python3 scripts/test_dev_image.py
	python3 scripts/check_test_modules.py

DEMO_ADMIN ?= root
DEMO_PASSWORD ?= demo-password
DEMO_SETUP_TOKEN ?= demo-setup-token-not-a-secret
# Two-factor and webhooks need a key; this one protects only throwaway demo data
DEMO_SECRET_KEY ?= 0000000000000000000000000000000000000000000000000000000000000001
PYN_ADDR ?= 127.0.0.1:7878
DEV_WEB_ORIGINS ?= http://localhost:5173,http://127.0.0.1:5173

dev: build
	@$(MAKE) --no-print-directory start PYN_SETUP_TOKEN=$(DEMO_SETUP_TOKEN) \
		PYN_SECRET_KEY=$(or $(PYN_SECRET_KEY),$(DEMO_SECRET_KEY)) PYN_REGISTRATION=open PYN_EMAIL_VERIFICATION=false PYN_ALLOWED_ORIGINS=$(DEV_WEB_ORIGINS) PYN_ADDR=$(PYN_ADDR) PYN_CONFIG=scripts/demo.pyn.toml
	@PYN_SERVER=http://$(PYN_ADDR) PYN_SETUP_TOKEN=$(DEMO_SETUP_TOKEN) DEMO_ADMIN=$(DEMO_ADMIN) DEMO_PASSWORD=$(DEMO_PASSWORD) scripts/demo.sh
	@echo
	@echo "server   http://$(PYN_ADDR) ($(if $(PYN_DATABASE_URL),postgres,in-memory); stop with make stop)"
	@echo "sign in  $(DEMO_ADMIN) / $(DEMO_PASSWORD)   alice / alice-password   bob / bob-password"
	@echo "web      cd ../pyn-web && npm run dev"

demo:
	cargo build -p pyn-vcs
	scripts/demo.sh

docs-check:
	python3 scripts/check_docs.py

boundary-check:
	python3 scripts/check_public_boundary.py

upgrade-check:
	python3 scripts/check_migrations.py
	python3 scripts/check_api_break.py
	cd scripts && python3 -m unittest test_check_migrations test_check_api_break

oracle-text-check:
	python3 scripts/check_oracle_text.py
	python3 scripts/test_check_oracle_text.py

dev-image-test:
	python3 scripts/test_dev_image.py

ci-scope-test:
	python3 scripts/test_ci_scope.py

test-modules-check:
	python3 scripts/check_test_modules.py

helm-check:
	scripts/check-helm.sh

openapi:
	PYN_UPDATE_OPENAPI=1 cargo test -p pyn-server --test it -- openapi::

cli-docs:
	PYN_UPDATE_CLI_DOCS=1 cargo test -p pyn-vcs --bin pyn -- cli_docs::

check-fast: fmt-check lint test

check: check-fast release-test install-test

# VER, TITLE, SKIP_CHECKS, FORCE_CHECKS and YES reach the script through the environment.
release:
	@scripts/release.sh

release-skip-tests:
	@SKIP_CHECKS=1 scripts/release.sh

release-publish:
	@scripts/release.sh publish

release-all:
	@scripts/release-all.sh

release-test:
	@scripts/test-release.sh
	@scripts/test-smoke-token.sh
	@scripts/test-publish-crates.sh

install-test:
	@scripts/test-install.sh
	@scripts/test-compose.sh
	@scripts/test-check-env.sh
	@scripts/test-backup-bucket.sh

release-smoke:
	@scripts/smoke-release.sh "$(VER)" $(WEB_VER)

quickstart-smoke:
	cargo build -p pyn-server -p pyn-vcs
	@scripts/smoke-release.sh --quickstart

# Not part of check: builds release binaries and moves gigabytes through a local server (issue #1546).
bench-transfer:
	cargo build --release -p pyn-vcs -p pyn-server
	@scripts/bench/transfer.sh

clean:
	cargo clean
	rm -rf $(RUN_DIR)
