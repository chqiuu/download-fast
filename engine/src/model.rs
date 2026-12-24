use serde::{Deserialize, Serialize};

/// 续传时用来确认「文件没变」的校验器。
///
/// 不少服务器（尤其是带缓存代理的）对 HEAD 与 GET 返回的 ETag 并不一致，
/// 直接拿 HEAD 的 ETag 发 `If-Range` 会被判成不匹配，服务器退回 200 全量响应。
/// 所以探测阶段会实际试一遍，挑一个真能拿到 206 的校验器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Validator {
    Etag(String),
    LastModified(String),
    #[default]
    Disabled,
}

impl Validator {
    pub fn header_value(&self) -> Option<&str> {
        match self {
            Validator::Etag(value) | Validator::LastModified(value) => Some(value.as_str()),
            Validator::Disabled => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Piece {
    pub start: u64,
    pub end: Option<u64>,
    pub received: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
}

fn default_provider() -> String {
    "http-range".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub url: String,
    pub filename: String,
    pub part_path: String,
    pub final_path: String,
    pub status: TaskStatus,
    pub error: Option<String>,
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub validator: Validator,
    pub created_at_ms: u64,
    pub pieces: Vec<Piece>,
    #[serde(default)]
    pub accept_ranges: Option<bool>,
    /// Wall-clock completion time, used for the history view.
    #[serde(default)]
    pub completed_at_ms: Option<u64>,
    /// Per-task speed cap in bytes/sec; zero means use only the global limit.
    #[serde(default)]
    pub speed_limit_bps: u64,
    /// Headers sent to the origin server (Referer, Cookie, User-Agent, ...).
    /// They are persisted with the task because they may be needed on resume.
    #[serde(default)]
    pub request_headers: std::collections::BTreeMap<String, String>,
    /// Automatic network retries already used by this task.
    #[serde(default)]
    pub auto_retries: u32,
    /// Whether the last failure is eligible for automatic retry after restart.
    #[serde(default)]
    pub last_failure_retryable: bool,
    /// Wall-clock time at which a failed task should be resumed automatically.
    #[serde(default)]
    pub auto_retry_at_ms: Option<u64>,
    /// Engine-selected download provider: `http-range` (including migrated
    /// tasks) or `hls`.
    #[serde(default = "default_provider")]
    pub provider: String,
    /// HLS VOD segment counters. None/0 for ordinary HTTP Range tasks.
    #[serde(default)]
    pub hls_segments_total: Option<u32>,
    #[serde(default)]
    pub hls_segments_completed: u32,
}

impl Task {
    pub fn bytes_received(&self) -> u64 {
        self.pieces.iter().map(|piece| piece.received).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub id: String,
    pub url: String,
    pub filename: String,
    pub status: TaskStatus,
    pub error: Option<String>,
    pub total_bytes: Option<u64>,
    pub bytes_received: u64,
    pub speed_bps: u64,
    pub pieces: Vec<Piece>,
    pub final_path: String,
    pub completed_at_ms: Option<u64>,
    pub speed_limit_bps: u64,
    pub auto_retry_at_ms: Option<u64>,
    pub auto_retries: u32,
    pub provider: String,
    pub hls_segments_total: Option<u32>,
    pub hls_segments_completed: u32,
}

pub const MIN_PIECE: u64 = 4 * 1024 * 1024;
pub const MAX_CONNECTIONS: usize = 32;
pub const MAX_PIECES: usize = 256;
pub const MAX_ACTIVE_TASKS: usize = 2;
/// 在途分段剩余超过这个长度时，空闲连接才把它一分为二。
///
/// 这个值决定了任务尾声能并行到什么程度。设太大（比如 8 MiB）的话，
/// 最后剩下几个只剩一两 MB 的慢速分段没法再切，只能单连接死磕，
/// 大文件会长时间卡在 99%。设小一点让空闲连接也能分担尾部分段，
/// 代价只是多几个分片记录。
pub const MIN_SPLIT_REMAINING: u64 = 1024 * 1024;

/// 从游标之前仍在下载的分段里，把剩余最多的一段从中间切开。
/// 新段追加在末尾，返回它的下标。剩余不超过 [`MIN_SPLIT_REMAINING`] 时不切。
pub fn split_largest_remainder(pieces: &mut Vec<Piece>, cursor: usize) -> Option<usize> {
    let mut best: Option<(usize, u64)> = None;
    for (index, piece) in pieces.iter().enumerate().take(cursor) {
        let Some(end) = piece.end else {
            continue;
        };
        if end < piece.start {
            continue;
        }
        let len = end - piece.start;
        if piece.received >= len {
            continue;
        }
        let remaining = len - piece.received;
        if remaining <= MIN_SPLIT_REMAINING {
            continue;
        }
        if best.is_none_or(|(_, have)| remaining > have) {
            best = Some((index, remaining));
        }
    }
    let (index, remaining) = best?;
    let piece = &pieces[index];
    let end = piece.end?;
    let tail = remaining / 2;
    let head = remaining - tail;
    if head == 0 || tail == 0 {
        return None;
    }
    let split_at = piece.start + piece.received + head;
    if split_at <= piece.start + piece.received || split_at >= end {
        return None;
    }
    pieces[index].end = Some(split_at);
    pieces.push(Piece {
        start: split_at,
        end: Some(end),
        received: 0,
    });
    Some(pieces.len() - 1)
}

pub fn plan_pieces(total_bytes: Option<u64>, accept_ranges: bool) -> Vec<Piece> {
    let Some(total) = total_bytes else {
        return vec![Piece {
            start: 0,
            end: None,
            received: 0,
        }];
    };
    if !accept_ranges || total <= MIN_PIECE {
        return vec![Piece {
            start: 0,
            end: Some(total),
            received: 0,
        }];
    }
    let piece_size = MIN_PIECE.max(total.div_ceil(MAX_PIECES as u64));
    let mut pieces = Vec::new();
    let mut start = 0u64;
    while start < total {
        let end = (start + piece_size).min(total);
        pieces.push(Piece {
            start,
            end: Some(end),
            received: 0,
        });
        start = end;
    }
    pieces
}

pub fn connection_count(pieces: &[Piece]) -> usize {
    pieces.len().clamp(1, MAX_CONNECTIONS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_or_unknown_or_no_range_is_one_piece() {
        assert_eq!(
            plan_pieces(None, true),
            vec![Piece {
                start: 0,
                end: None,
                received: 0
            }]
        );
        assert_eq!(
            plan_pieces(Some(MIN_PIECE), true),
            vec![Piece {
                start: 0,
                end: Some(MIN_PIECE),
                received: 0
            }]
        );
        assert_eq!(
            plan_pieces(Some(MIN_PIECE * 8), false),
            vec![Piece {
                start: 0,
                end: Some(MIN_PIECE * 8),
                received: 0
            }]
        );
        assert_eq!(connection_count(&plan_pieces(Some(MIN_PIECE), true)), 1);
    }

    #[test]
    fn eight_mib_ranges_split_into_two_pieces() {
        let pieces = plan_pieces(Some(MIN_PIECE * 2), true);
        assert_eq!(
            pieces,
            vec![
                Piece {
                    start: 0,
                    end: Some(MIN_PIECE),
                    received: 0
                },
                Piece {
                    start: MIN_PIECE,
                    end: Some(MIN_PIECE * 2),
                    received: 0
                },
            ]
        );
        assert_eq!(connection_count(&pieces), 2);
    }

    #[test]
    fn piece_count_never_exceeds_256_and_connections_cap_at_16() {
        let total = MIN_PIECE * 1000;
        let pieces = plan_pieces(Some(total), true);
        assert!(pieces.len() <= MAX_PIECES);
        assert_eq!(pieces.first().unwrap().start, 0);
        assert_eq!(pieces.last().unwrap().end, Some(total));
        let mut cursor = 0u64;
        for piece in &pieces {
            assert_eq!(piece.start, cursor);
            cursor = piece.end.unwrap();
        }
        assert_eq!(connection_count(&pieces), MAX_CONNECTIONS);
    }

    #[test]
    fn idle_split_halves_the_largest_in_flight_remainder() {
        let start = 64 * 1024;
        let received = 1024 * 1024;
        let end = start + received + 16 * 1024 * 1024;
        let mut pieces = vec![
            Piece {
                start: 0,
                end: Some(start),
                received: start,
            },
            Piece {
                start,
                end: Some(end),
                received,
            },
        ];
        let cursor = pieces.len();
        let index = split_largest_remainder(&mut pieces, cursor).unwrap();
        assert_eq!(index, 2);
        let remaining = end - (start + received);
        let split_at = start + received + (remaining - remaining / 2);
        assert_eq!(pieces[1].end, Some(split_at));
        assert_eq!(
            pieces[2],
            Piece {
                start: split_at,
                end: Some(end),
                received: 0,
            }
        );
    }

    #[test]
    fn idle_split_leaves_short_or_unclaimed_pieces() {
        let mut short = vec![Piece {
            start: 0,
            end: Some(MIN_SPLIT_REMAINING),
            received: 0,
        }];
        let cursor = short.len();
        assert!(split_largest_remainder(&mut short, cursor).is_none());
        assert_eq!(short.len(), 1);

        let mut unclaimed = vec![
            Piece {
                start: 0,
                end: Some(100),
                received: 100,
            },
            Piece {
                start: 100,
                end: Some(100 + 16 * 1024 * 1024),
                received: 0,
            },
        ];
        assert!(split_largest_remainder(&mut unclaimed, 1).is_none());
        assert_eq!(unclaimed.len(), 2);
    }
}
