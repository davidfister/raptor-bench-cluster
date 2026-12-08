fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::compile_protos("../external/parallel-qsim-berlin/src/main/proto/routing.proto")?;
    Ok(())
}
