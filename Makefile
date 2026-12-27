.PHONY: check test generate check-generated up down

check:
	cargo fmt --all --check
	cargo clippy --workspace --all-targets --all-features -- -D warnings
	cargo test --workspace

test:
	cargo test --workspace

generate:
	go tool buf generate
	cargo run --quiet --package zaporteiro-codegen

check-generated: generate
	@test -z "$$(git status --porcelain -- src/generated sdk-go)" || { \
		echo "generated code is out of date: commit the output of make generate" >&2; \
		git status --porcelain -- src/generated sdk-go >&2; \
		exit 1; \
	}

up:
	docker compose up -d --wait

down:
	docker compose down
