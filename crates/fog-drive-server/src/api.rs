use axum::Json;
use axum::Router;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use fog_drive_core::CoreError;
use fog_drive_core::Drive;
use fog_drive_core::Entry;
use serde::Deserialize;
use std::sync::Arc;

pub fn router(drive: Arc<Drive>) -> Router {
	Router::new()
		.route("/healthz", get(health))
		.route("/api/files/{*path}", get(read_file).put(write_file).delete(delete_file))
		.route("/api/entries/{*path}", get(list_entries))
		.route("/api/dirs/{*path}", post(make_dir))
		.with_state(drive)
}

async fn health() -> &'static str {
	"ok"
}

#[derive(Deserialize)]
struct ReadParams {
	offset: Option<u64>,
	/// Read length; absent means "to the end of the file".
	length: Option<u64>,
}

async fn read_file(
	State(drive): State<Arc<Drive>>,
	Path(path): Path<String>,
	Query(params): Query<ReadParams>,
) -> Result<Response, ApiError> {
	let size = drive.stat(&path).await.map_err(ApiError::from)?.size;
	let offset = params.offset.unwrap_or(0);
	let length = params.length.unwrap_or(size.saturating_sub(offset));
	let data = drive.read_range(&path, offset, length).await.map_err(ApiError::from)?;
	Ok((
		axum::http::StatusCode::OK,
		[(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
		data,
	)
		.into_response())
}

#[derive(Deserialize)]
struct WriteParams {
	/// Absolute offset to write at; defaults to 0 (append at end).
	offset: Option<u64>,
}

async fn write_file(
	State(drive): State<Arc<Drive>>,
	Path(path): Path<String>,
	Query(params): Query<WriteParams>,
	body: axum::body::Bytes,
) -> Result<StatusCode, ApiError> {
	let offset = match params.offset {
		Some(offset) => offset,
		None => drive.stat(&path).await.map_err(ApiError::from)?.size,
	};
	drive
		.write_file_at(&path, &body, offset, fog_drive_core::CrashPoint::None)
		.await
		.map_err(ApiError::from)?;
	Ok(StatusCode::CREATED)
}

async fn delete_file(State(drive): State<Arc<Drive>>, Path(path): Path<String>) -> Result<StatusCode, ApiError> {
	drive.delete_file(&path).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn list_entries(State(drive): State<Arc<Drive>>, Path(path): Path<String>) -> Result<Json<Vec<Entry>>, ApiError> {
	Ok(Json(drive.list(&path).await?))
}

async fn make_dir(State(drive): State<Arc<Drive>>, Path(path): Path<String>) -> Result<StatusCode, ApiError> {
	drive.create_dir(&path).await?;
	Ok(StatusCode::CREATED)
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
	fn into_response(self) -> axum::response::Response {
		(self.0, self.1).into_response()
	}
}

impl From<CoreError> for ApiError {
	fn from(error: CoreError) -> Self {
		let status = match &error {
			CoreError::NotFound(_) => StatusCode::NOT_FOUND,
			CoreError::AlreadyExists(_) => StatusCode::CONFLICT,
			CoreError::InvalidPath(_) | CoreError::NotDirectory(_) => StatusCode::BAD_REQUEST,
			CoreError::InjectedCrash => StatusCode::INTERNAL_SERVER_ERROR,
			_ => StatusCode::INTERNAL_SERVER_ERROR,
		};
		ApiError(status, error.to_string())
	}
}
