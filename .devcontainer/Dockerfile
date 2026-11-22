FROM rust:1-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
        btrfs-progs git jq nodejs npm \
    && rm -rf /var/lib/apt/lists/*

RUN npm install -g @anthropic-ai/claude-code
