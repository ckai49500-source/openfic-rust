//! OpenFic Rust sidecar 入口。
//!
//! P1-1 仅打印版本信息；P1-4 实现 stdio 协议服务（握手、chunk.split、health、version）。

fn main() {
    println!(
        "openfic-sidecar {} (protocol v{})",
        env!("CARGO_PKG_VERSION"),
        openfic_ipc::PROTOCOL_VERSION
    );
}
