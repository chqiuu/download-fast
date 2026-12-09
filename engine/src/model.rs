use serde::{Deserialize, Serialize};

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
    pub etag: Option<String>,
    pub created_at_ms: u64,
    pub pieces: Vec<Piece>,
    #[serde(default)]
    pub accept_ranges: Option<bool>,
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
}

pub const MIN_PIECE: u64 = 4 * 1024 * 1024;
pub const MAX_CONNECTIONS: usize = 16;
pub const MAX_PIECES: usize = 256;
pub const MAX_ACTIVE_TASKS: usize = 2;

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
}
