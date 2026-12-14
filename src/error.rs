use thiserror::Error;

#[derive(Error, Debug)]
pub enum AppError {
    #[error("tmux error: {0}")]
    Tmux(String),

    #[error("rex error: {0}")]
    Rex(String),

    #[error("setup error: {0}")]
    Setup(String),

    /// Messages from the `bork issue launch` handoff, shown as is.
    #[error("{0}")]
    Launch(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("linear error: {0}")]
    Linear(String),
}
