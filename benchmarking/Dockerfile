FROM rust:1.100.1-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
        fuse3 git ripgrep python3 \
    && rm -rf /var/lib/apt/lists/*

RUN cargo install sccache --locked --version 0.21.0

RUN rustup component add rust-src

ARG RA_COMMIT=a460e2f60cad4f54c04f4e634ca3d9a93ebb499d
RUN git init -q /work/ra \
    && git -C /work/ra remote add origin https://github.com/rust-lang/rust-analyzer \
    && git -C /work/ra fetch -q --depth 1 origin $RA_COMMIT \
    && git -C /work/ra -c advice.detachedHead=false checkout -q FETCH_HEAD \
    && git -C /work/ra checkout -q -b bench \
    && git -C /work/ra config user.name bench \
    && git -C /work/ra config user.email bench@localhost

RUN cargo fetch --locked --manifest-path /work/ra/Cargo.toml

RUN cargo new -q /work/fixture \
    && mkdir -p /work/fixture/src/shapes \
    && printf '%s\n' \
        'pub trait Area { fn area(&self) -> f64; }' \
        'pub struct Circle { pub r: f64 }' \
        'pub struct Rect { pub w: f64, pub h: f64 }' \
        'impl Area for Circle { fn area(&self) -> f64 { 3.14159 * self.r * self.r } }' \
        'impl Area for Rect { fn area(&self) -> f64 { self.w * self.h } }' \
        > /work/fixture/src/shapes/mod.rs \
    && printf '%s\n' \
        'mod shapes;' \
        'use shapes::{Area, Circle, Rect};' \
        'fn total(items: &[Box<dyn Area>]) -> f64 { items.iter().map(|s| s.area()).sum() }' \
        'fn main() {' \
        '    let items: Vec<Box<dyn Area>> = vec![Box::new(Circle { r: 1.0 }), Box::new(Rect { w: 2.0, h: 3.0 })];' \
        '    println!("{}", total(&items));' \
        '}' \
        > /work/fixture/src/main.rs

COPY trees/Cargo.toml trees/Cargo.lock /src/trees/
COPY trees/src /src/trees/src
RUN cargo build -q --release --manifest-path /src/trees/Cargo.toml --bin treesfs \
    && cp /src/trees/target/release/treesfs /usr/local/bin/treesfs

COPY benchmarking /bench
WORKDIR /bench
