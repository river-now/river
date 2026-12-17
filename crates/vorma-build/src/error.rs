//! Error types returned by `vorma-build` operations.

use std::path::PathBuf;

use thiserror::Error;

/// Failure returned by a `vorma-build` build, validation, or development run.
#[derive(Debug, Error)]
pub enum BuildError {
	/// Invalid request file or incomplete test operation.
	#[error("request test: {0}")]
	RequestTest(String),

	/// A shutdown signal interrupted the operation before publication.
	#[error("build interrupted")]
	Interrupted,

	/// Reading from an operating-system shutdown channel failed.
	#[error("shutdown channel error: {0}")]
	ShutdownChannel(std::io::Error),

	/// Shutdown signals could not be supervised.
	#[error("shutdown signal error: {0}")]
	ShutdownSignal(#[from] primitives_rs::processes::shutdown_signals::ShutdownSignalError),

	/// The build configuration contains an invalid or conflicting setting.
	#[error("invalid Vorma build configuration: {0}")]
	InvalidConfig(String),

	/// Reading or parsing the server's declaration contract failed.
	#[error("failed to load Vorma declaration contract: {0}")]
	Contract(String),

	/// Collecting or publishing a static public asset failed.
	#[error("static public asset error at {}: {message}", path.display())]
	StaticPublicAsset {
		/// The source or destination path associated with the failure.
		path: PathBuf,
		/// Human-readable description of the failure.
		message: String,
	},

	/// Compiling or rewriting CSS with LightningCSS failed.
	#[error("CSS build error at {}: {message}", path.display())]
	Css {
		/// The CSS source path that failed to bundle or transform.
		path: PathBuf,
		/// Human-readable description of the failure.
		message: String,
	},

	/// Bundling browser modules with Rolldown failed.
	#[error("browser bundle failed: {0}")]
	Bundle(String),

	/// Generating or writing `vorma.gen.app.ts` failed.
	#[error("TypeScript contract generation failed: {0}")]
	TsGen(String),

	/// Running a configured pre-build hook or server check command failed.
	#[error("command failed ({command}): {message}")]
	Command {
		/// Display form of the command that ran.
		command: String,
		/// Human-readable description of the failure.
		message: String,
	},

	/// Staging, validating, or publishing build artifacts failed.
	#[error("artifact publication failed: {0}")]
	Publication(String),

	/// The build is active. Retrying the build cannot undo publication.
	#[error("published build {client_build_id}, but cleanup failed: {message}")]
	PublishedWithCleanupFailure {
		/// Identifier in the active manifest.
		client_build_id: String,
		/// The failed cleanup operation.
		message: String,
	},

	/// The supervisor could not confirm the subprocess outcome.
	#[error("process supervision failed: {0}")]
	ProcessSupervision(#[from] primitives_rs::processes::child_processes::ProcessError),

	/// Development failed and the supervisor also failed to stop the server.
	#[error("{cause}. Server cleanup also failed: {cleanup}")]
	DevCleanup {
		/// The initial development error.
		#[source]
		cause: Box<BuildError>,
		/// The error that the supervisor returned during cleanup.
		cleanup: Box<BuildError>,
	},

	/// Development orchestration or server supervision failed.
	#[error("development session error: {0}")]
	Dev(String),

	/// An I/O error occurred.
	#[error("I/O error at {}: {source}", path.display())]
	Io {
		/// Path associated with the I/O operation.
		path: PathBuf,
		/// Underlying standard I/O error.
		#[source]
		source: std::io::Error,
	},
}

impl BuildError {
	pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
		Self::Io {
			path: path.into(),
			source,
		}
	}
}
