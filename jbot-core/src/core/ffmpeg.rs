use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

pub async fn get_duration(input: &Path) -> Result<Option<Duration>, FFprobeError> {
    let stdout = FFprobe::new()
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(input)
        .run()
        .await?;

    Ok(stdout.trim().parse().ok().map(Duration::from_secs_f64))
}

pub async fn get_dimension(input: &Path) -> Result<Option<(u32, u32)>, FFprobeError> {
    let stdout = FFprobe::new()
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(input)
        .run()
        .await?;

    Ok(stdout
        .trim()
        .split_once(',')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))))
}

/// Resize if the dimension of `input` big than `limit`, returns whether it was resized.
pub async fn resize_within(
    input: &Path,
    output: &Path,
    limit: u32,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let Some((width, height)) = get_dimension(input).await? else {
        return Err("get dimension failed".into());
    };

    if width <= limit && height <= limit {
        return Ok(false);
    }

    let scale = if width > height {
        format!("scale={}:-1", limit)
    } else {
        format!("scale=-1:{}", limit)
    };

    FFmpeg::new()
        .arg("-i")
        .arg(input)
        .arg("-vf")
        .arg(scale)
        .arg("-y")
        .arg(output)
        .run()
        .await?;

    Ok(true)
}

enum ErrorKind {
    FFmpeg,
    FFprobe,
}

impl ErrorKind {
    const fn new(n: u8) -> Self {
        match n {
            0 => Self::FFmpeg,
            1 => Self::FFprobe,
            _ => unreachable!(),
        }
    }

    const fn as_u8(&self) -> u8 {
        match self {
            Self::FFmpeg => 0,
            Self::FFprobe => 1,
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        match self {
            Self::FFmpeg => write!(f, "ffmpeg"),
            Self::FFprobe => write!(f, "ffprobe"),
        }
    }
}

pub type FFmpegError = Error<{ ErrorKind::FFmpeg.as_u8() }>;
pub type FFprobeError = Error<{ ErrorKind::FFprobe.as_u8() }>;

#[derive(Debug)]
pub enum Error<const T: u8> {
    Io(io::Error),
    ProcessExitedUnexpected,
    Failed { code: i32, stderr: String },
}

impl<const T: u8> std::error::Error for Error<T> {}

impl<const T: u8> fmt::Display for Error<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        match self {
            Self::Io(error) => write!(f, "io error: {error}"),
            Self::ProcessExitedUnexpected => {
                write!(f, "{} process exited unexpected", ErrorKind::new(T))
            }
            Self::Failed { code, stderr } => write!(
                f,
                "{} process exit with code {code}: {stderr}",
                ErrorKind::new(T)
            ),
        }
    }
}

impl<const T: u8> From<io::Error> for Error<T> {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

pub struct FFprobe {
    bin: OsString,
    args: Vec<OsString>,
}

impl Default for FFprobe {
    fn default() -> Self {
        Self::new()
    }
}

impl FFprobe {
    pub fn new() -> Self {
        Self {
            bin: OsString::from("ffprobe"),
            args: Vec::new(),
        }
    }

    /// Sets ffprobe bin path, defaults `ffprobe`.
    ///
    /// See [`Command::new`].
    pub fn binary(mut self, bin: impl AsRef<OsStr>) -> Self {
        self.bin = bin.as_ref().to_os_string();
        self
    }

    /// Adds an argument to pass to the program.
    ///
    /// See [`Command::arg`].
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Adds multiple arguments to pass to the program.
    ///
    /// See [`Command::args`].
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for a in args {
            self.args.push(a.as_ref().to_os_string());
        }
        self
    }

    pub async fn run(self) -> Result<String, FFprobeError> {
        let output: Output = Command::new(self.bin).args(self.args).output().await?;

        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if let Some(code) = output.status.code() {
                Err(FFprobeError::Failed {
                    code,
                    stderr: stderr.trim().to_string(),
                })
            } else {
                Err(FFprobeError::ProcessExitedUnexpected)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct FFmpeg {
    bin: OsString,
    args: Vec<OsString>,
}

impl Default for FFmpeg {
    fn default() -> Self {
        Self::new()
    }
}

impl FFmpeg {
    pub fn new() -> Self {
        Self {
            bin: OsString::from("ffmpeg"),
            args: Vec::new(),
        }
    }

    /// Custom ffmpeg bin path, defaults `ffmpeg`.
    ///
    /// See [`Command::new`].
    pub fn binary(mut self, bin: impl AsRef<OsStr>) -> Self {
        self.bin = bin.as_ref().to_os_string();
        self
    }

    /// Adds an argument to pass to the program.
    ///
    /// See [`Command::arg`].
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Adds multiple arguments to pass to the program.
    ///
    /// See [`Command::args`].
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for a in args {
            self.args.push(a.as_ref().to_os_string());
        }
        self
    }

    /// 添加输入文件：`-i <input>`
    pub fn input(mut self, input: impl AsRef<OsStr>) -> Self {
        self = self.arg("-i").arg(input);
        self
    }

    /// 添加输出文件
    pub fn output(mut self, output: impl AsRef<OsStr>) -> Self {
        self = self.arg(output);
        self
    }

    /// 强制覆盖输出：`-y`
    pub fn overwrite(self) -> Self {
        self.arg("-y")
    }

    /// 执行 FFmpeg（不跟踪进度）
    pub async fn run(self) -> Result<(), FFmpegError> {
        self.run_with_progress(|_current_ms, _total_ms| {}).await
    }

    /// 执行 FFmpeg，并通过回调报告进度 `(current_ms, total_ms)`
    /// `total_ms`：总时长（毫秒），无法获取时为 `None`
    pub async fn run_with_progress<F>(self, callback: F) -> Result<(), FFmpegError>
    where
        F: Fn(usize, Option<usize>),
    {
        let mut child = Command::new(&self.bin)
            .arg("-hide_banner")
            .arg("-progress")
            .arg("pipe:2")
            .arg("-nostats")
            .args(&self.args)
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("failed to capture ffmpeg stderr"))?;

        let mut lines = BufReader::new(stderr).lines();
        let mut stderr_buf = String::new();

        let mut total_ms: Option<usize> = None;
        let mut last_ms: Option<usize> = None;

        while let Some(line) = lines.next_line().await? {
            stderr_buf.push_str(&line);
            stderr_buf.push('\n');

            if total_ms.is_none()
                && let Some(duration) = parse_duration_line(&line)
            {
                total_ms = Some(duration);
            }

            if let Some(current_ms) = parse_progress_time(&line)
                .or_else(|| parse_out_time_us(&line))
                .or_else(|| parse_stats_time(&line))
                && last_ms != Some(current_ms)
            {
                last_ms = Some(current_ms);
                callback(current_ms, total_ms);
            }
        }

        let status = child.wait().await?;
        if status.success() {
            Ok(())
        } else {
            match status.code() {
                Some(code) => Err(Error::Failed {
                    code,
                    stderr: stderr_buf,
                }),
                None => Err(Error::ProcessExitedUnexpected),
            }
        }
    }
}

/// 解析：Duration: 00:01:23.45, start: ...
fn parse_duration_line(line: &str) -> Option<usize> {
    let (_, value) = line.split_once("Duration:")?;
    let value = value.trim_start().split(',').next()?.trim();

    if value == "N/A" {
        return None;
    }

    parse_timestamp_ms(value)
}

/// 解析：out_time=00:00:10.123456
fn parse_progress_time(line: &str) -> Option<usize> {
    let value = line.trim().strip_prefix("out_time=")?;
    parse_timestamp_ms(value)
}

/// 解析：out_time_us=10123456
fn parse_out_time_us(line: &str) -> Option<usize> {
    let value = line.trim().strip_prefix("out_time_us=")?;
    let microseconds = value.parse::<u128>().ok()?;
    usize::try_from(microseconds / 1_000).ok()
}

/// 兼容普通 FFmpeg 日志：
/// frame=... time=00:00:10.12 bitrate=...
fn parse_stats_time(line: &str) -> Option<usize> {
    let index = line.find("time=")?;
    let value = line[index + "time=".len()..].split_whitespace().next()?;

    parse_timestamp_ms(value)
}

/// 将 HH:MM:SS、HH:MM:SS.xx 或 HH:MM:SS.xxxxxx 转为毫秒。
fn parse_timestamp_ms(value: &str) -> Option<usize> {
    let value = value.trim();

    // 负时间戳通常出现在某些滤镜或编码器初始化阶段，将其视为 0。
    if value.starts_with('-') {
        return Some(0);
    }

    let mut parts = value.split(':');

    let hours = parts.next()?.parse::<u128>().ok()?;
    let minutes = parts.next()?.parse::<u128>().ok()?;
    let seconds_part = parts.next()?;

    if parts.next().is_some() {
        return None;
    }

    let (seconds, fraction) = match seconds_part.split_once('.') {
        Some((seconds, fraction)) => (seconds, fraction),
        None => (seconds_part, ""),
    };

    let seconds = seconds.parse::<u128>().ok()?;

    // 小数部分截断或补齐到 3 位毫秒。
    let mut millis_text = String::with_capacity(3);
    for ch in fraction.chars().take(3) {
        if !ch.is_ascii_digit() {
            break;
        }
        millis_text.push(ch);
    }

    while millis_text.len() < 3 {
        millis_text.push('0');
    }

    let millis = millis_text.parse::<u128>().ok()?;

    let total_ms = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(millis)?;

    usize::try_from(total_ms).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "expensive"]
    async fn test_ffmpeg() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = path.parent().unwrap();
        let status = FFmpeg::new()
            .arg("-y")
            .input(path.join("target/input.mp4"))
            .output(path.join("target/output.mp4"))
            .run_with_progress(|current, total| {
                println!("{} / {:?}", current, total);
            })
            .await
            .unwrap();
        let _ = dbg!(status);
    }
}
