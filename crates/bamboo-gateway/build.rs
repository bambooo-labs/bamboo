// SPDX-License-Identifier: Elastic-2.0
//! Compile `proto/bamboo/v1/gateway.proto` with the pure-Rust `protox` compiler
//! (no system `protoc` required) and generate tonic client/server code.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_root = "../../proto";
    let fds = protox::compile(["bamboo/v1/gateway.proto"], [proto_root])?;
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_fds(fds)?;
    println!("cargo:rerun-if-changed={proto_root}/bamboo/v1/gateway.proto");
    Ok(())
}
