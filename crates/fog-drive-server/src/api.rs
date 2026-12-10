use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::Path;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::routing::post;
use fog_drive_core::CoreError;
use fog_drive_core::Drive;
use fog_drive_core::Entry;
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

async fn read_file(State(drive): State<Arc<Drive>>, Path(path): Path<String>) -> Result<Vec<u8>, ApiError> {
	Ok(drive.read_file(&path).await?)
}

async fn write_file(
	State(drive): State<Arc<Drive>>,
	Path(path): Path<String>,
	body: Bytes,
) -> Result<StatusCode, ApiError> {
	drive.write_file(&path, &body).await?;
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
