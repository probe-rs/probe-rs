#[cfg(feature = "remote")]
use anyhow::Context as _;
use postcard_rpc::header::VarHeader;
use probe_rs_rpc::file::{AppendFileRequest, CreateFileResponse, RemoveFileRequest};

use crate::rpc::functions::RpcContext;
use probe_rs_rpc::NoResponse;

#[cfg(feature = "remote")]
use crate::rpc::functions::convert::lift;

#[cfg(feature = "remote")]
use tempfile::NamedTempFile;

#[cfg(feature = "remote")]
pub async fn create_temp_file(
    ctx: &mut RpcContext,
    _header: VarHeader,
    _req: (),
) -> CreateFileResponse {
    // TODO: avoid temp files altogether
    let file = lift(NamedTempFile::new().context("Failed to write temporary file"))?;
    let path = file.path().to_path_buf().display().to_string();
    tracing::info!("Created temporary file {}", path);
    let key = lift(ctx.state.add_upload(file, ctx.max_uploads))?;

    Ok(probe_rs_rpc::file::TempFile { path, key })
}

#[cfg(not(feature = "remote"))]
pub async fn create_temp_file(
    _ctx: &mut RpcContext,
    _header: VarHeader,
    _req: (),
) -> CreateFileResponse {
    Err("Not supported".into())
}

#[cfg(feature = "remote")]
pub async fn append_temp_file(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: AppendFileRequest,
) -> NoResponse {
    lift(
        ctx.state
            .append_to_upload(request.key, &request.data, ctx.max_upload_size),
    )
}

#[cfg(not(feature = "remote"))]
pub async fn append_temp_file(
    _ctx: &mut RpcContext,
    _header: VarHeader,
    _request: AppendFileRequest,
) -> NoResponse {
    Err("Not supported".into())
}

#[cfg(feature = "remote")]
pub async fn remove_temp_file(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: RemoveFileRequest,
) -> NoResponse {
    lift(ctx.state.remove_upload(request.key))
}

#[cfg(not(feature = "remote"))]
pub async fn remove_temp_file(
    _ctx: &mut RpcContext,
    _header: VarHeader,
    _request: RemoveFileRequest,
) -> NoResponse {
    Err("Not supported".into())
}
