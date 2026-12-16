//! 五子棋规则与 AI。
//!
//! 棋盘固定 15×15；玩家执黑先手，AI 执白。这里不依赖宿主或 Telegram，
//! 所有落子、悔棋、胜负判断与 AI 选点都可以直接单测。

pub const SIZE: usize = 15;
pub const EMPTY: u8 = 0;
pub const BLACK: u8 = 1;
pub const WHITE: u8 = 2;

const DIRECTIONS: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (1, -1)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Playing,
    BlackWon,
    WhiteWon,
    Draw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Move {
    pub row: usize,
    pub col: usize,
    pub stone: u8,
}

impl Move {
    pub fn coordinate(self) -> String {
        coordinate(self.row, self.col)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub board: [[u8; SIZE]; SIZE],
    pub moves: Vec<Move>,
    pub outcome: Outcome,
    pub resigned: bool,
}

impl Default for Game {
    fn default() -> Self {
        Self::new()
    }
}

impl Game {
    pub fn new() -> Self {
        Self {
            board: [[EMPTY; SIZE]; SIZE],
            moves: Vec::new(),
            outcome: Outcome::Playing,
            resigned: false,
        }
    }

    /// 玩家落一子；若对局继续，AI 立即回一子。
    pub fn place_human(&mut self, row: usize, col: usize) -> Result<Outcome, String> {
        if self.outcome != Outcome::Playing {
            return Err("对局已经结束，点击“新对局”继续。".to_owned());
        }
        if row >= SIZE || col >= SIZE {
            return Err("位置超出棋盘范围。".to_owned());
        }
        if self.board[row][col] != EMPTY {
            return Err("这里已经有棋子了。".to_owned());
        }

        self.put(row, col, BLACK);
        if let Some(outcome) = self.terminal_outcome(row, col, BLACK) {
            self.outcome = outcome;
            return Ok(outcome);
        }

        let (ai_row, ai_col) = choose_ai_move(&self.board, &self.moves)
            .ok_or_else(|| "棋盘上没有可落子的位置。".to_owned())?;
        self.put(ai_row, ai_col, WHITE);
        if let Some(outcome) = self.terminal_outcome(ai_row, ai_col, WHITE) {
            self.outcome = outcome;
            return Ok(outcome);
        }
        Ok(Outcome::Playing)
    }

    /// 撤回玩家最近一手以及 AI 随后的应手。
    pub fn undo(&mut self) -> Option<Move> {
        let human_index = self.moves.iter().rposition(|m| m.stone == BLACK)?;
        let removed: Vec<Move> = self.moves.drain(human_index..).collect();
        for mv in &removed {
            self.board[mv.row][mv.col] = EMPTY;
        }
        self.outcome = Outcome::Playing;
        self.resigned = false;
        removed.into_iter().find(|mv| mv.stone == BLACK)
    }

    pub fn resign(&mut self) -> bool {
        if self.outcome != Outcome::Playing {
            return false;
        }
        self.resigned = true;
        self.outcome = Outcome::WhiteWon;
        true
    }

    fn put(&mut self, row: usize, col: usize, stone: u8) {
        self.board[row][col] = stone;
        self.moves.push(Move { row, col, stone });
    }

    fn terminal_outcome(&self, row: usize, col: usize, stone: u8) -> Option<Outcome> {
        if is_winning_move(&self.board, row, col, stone) {
            return Some(match stone {
                BLACK => Outcome::BlackWon,
                _ => Outcome::WhiteWon,
            });
        }
        if self.moves.len() == SIZE * SIZE {
            return Some(Outcome::Draw);
        }
        None
    }
}

/// 棋盘坐标 → `h8` 形式。
pub fn coordinate(row: usize, col: usize) -> String {
    if row >= SIZE || col >= SIZE {
        return String::new();
    }
    let column = (b'a' + col as u8) as char;
    format!("{column}{}", SIZE - row)
}

pub fn is_winning_move(board: &[[u8; SIZE]; SIZE], row: usize, col: usize, stone: u8) -> bool {
    if row >= SIZE || col >= SIZE || board[row][col] != stone {
        return false;
    }
    for (dr, dc) in DIRECTIONS {
        let mut count = 1usize;
        for sign in [1isize, -1] {
            let mut step = 1isize;
            loop {
                let next_row = row as isize + dr * step * sign;
                let next_col = col as isize + dc * step * sign;
                if next_row < 0
                    || next_row >= SIZE as isize
                    || next_col < 0
                    || next_col >= SIZE as isize
                {
                    break;
                }
                if board[next_row as usize][next_col as usize] != stone {
                    break;
                }
                count += 1;
                step += 1;
            }
        }
        if count >= 5 {
            return true;
        }
    }
    false
}

/// AI 选点：先取必胜点，再兼顾进攻与封堵，优先靠近中心。
pub fn choose_ai_move(board: &[[u8; SIZE]; SIZE], _moves: &[Move]) -> Option<(usize, usize)> {
    let candidates = candidates(board);
    if candidates.is_empty() {
        return None;
    }

    for &(row, col) in &candidates {
        if would_make_five(board, row, col, WHITE) {
            return Some((row, col));
        }
    }

    let center = (SIZE / 2) as i64;
    let mut best = None;
    let mut best_score = i64::MIN;
    for (row, col) in candidates {
        let attack = placement_score(board, row, col, WHITE);
        let defense = placement_score(board, row, col, BLACK);
        let mut score = attack * 115 / 100 + defense;
        if would_make_five(board, row, col, BLACK) {
            score += 1_000_000_000;
        }
        let distance = (row as i64 - center).abs() + (col as i64 - center).abs();
        score += (SIZE as i64 - distance).max(0) * 3;
        if score > best_score {
            best_score = score;
            best = Some((row, col));
        }
    }
    best
}

fn candidates(board: &[[u8; SIZE]; SIZE]) -> Vec<(usize, usize)> {
    let mut has_stone = false;
    let mut near = [[false; SIZE]; SIZE];
    for (row, cells) in board.iter().enumerate() {
        for (col, &cell) in cells.iter().enumerate() {
            if cell == EMPTY {
                continue;
            }
            has_stone = true;
            for dr in -2isize..=2 {
                for dc in -2isize..=2 {
                    let r = row as isize + dr;
                    let c = col as isize + dc;
                    if r >= 0 && r < SIZE as isize && c >= 0 && c < SIZE as isize {
                        near[r as usize][c as usize] = true;
                    }
                }
            }
        }
    }
    if !has_stone {
        return vec![(SIZE / 2, SIZE / 2)];
    }

    let mut out = Vec::new();
    for (row, cells) in board.iter().enumerate() {
        for (col, &cell) in cells.iter().enumerate() {
            if near[row][col] && cell == EMPTY {
                out.push((row, col));
            }
        }
    }
    if out.is_empty() {
        for (row, cells) in board.iter().enumerate() {
            for (col, &cell) in cells.iter().enumerate() {
                if cell == EMPTY {
                    out.push((row, col));
                }
            }
        }
    }
    out
}

fn would_make_five(board: &[[u8; SIZE]; SIZE], row: usize, col: usize, stone: u8) -> bool {
    if row >= SIZE || col >= SIZE || board[row][col] != EMPTY {
        return false;
    }
    let mut trial = *board;
    trial[row][col] = stone;
    is_winning_move(&trial, row, col, stone)
}

fn placement_score(board: &[[u8; SIZE]; SIZE], row: usize, col: usize, stone: u8) -> i64 {
    let opponent = if stone == WHITE { BLACK } else { WHITE };
    let mut score = 0i64;
    for (dr, dc) in DIRECTIONS {
        for len in [5usize, 6] {
            for anchor in 0..len {
                let start_row = row as isize - dr * anchor as isize;
                let start_col = col as isize - dc * anchor as isize;
                let mut blocked = false;
                let mut valid = true;
                let mut own = 1usize;
                for step in 0..len {
                    let r = start_row + dr * step as isize;
                    let c = start_col + dc * step as isize;
                    if r < 0 || r >= SIZE as isize || c < 0 || c >= SIZE as isize {
                        valid = false;
                        break;
                    }
                    let cell = board[r as usize][c as usize];
                    if cell == opponent {
                        blocked = true;
                        break;
                    }
                    if cell == stone {
                        own += 1;
                    }
                }
                if valid && !blocked {
                    score += window_weight(len, own);
                }
            }
        }
    }
    score
}

fn window_weight(len: usize, own: usize) -> i64 {
    match (len, own) {
        (5, 5) => 10_000_000,
        (5, 4) => 120_000,
        (5, 3) => 8_000,
        (5, 2) => 250,
        (5, 1) => 8,
        (6, 5..=usize::MAX) => 3_000_000,
        (6, 4) => 50_000,
        (6, 3) => 2_500,
        (6, 2) => 100,
        (6, 1) => 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinates_render_for_move_history() {
        assert_eq!(coordinate(7, 7), "h8");
        assert_eq!(coordinate(14, 0), "a1");
        assert_eq!(coordinate(0, 14), "o15");
    }

    #[test]
    fn five_in_a_row_wins_horizontally_and_diagonally() {
        let mut board = [[EMPTY; SIZE]; SIZE];
        board[6][3..8].fill(BLACK);
        assert!(is_winning_move(&board, 6, 3, BLACK));

        let mut board = [[EMPTY; SIZE]; SIZE];
        for step in 0..5 {
            board[2 + step][2 + step] = WHITE;
        }
        assert!(is_winning_move(&board, 6, 6, WHITE));
    }

    #[test]
    fn human_move_is_followed_by_ai_move() {
        let mut game = Game::new();
        let outcome = game.place_human(7, 7).unwrap();
        assert_eq!(outcome, Outcome::Playing);
        assert_eq!(game.moves.len(), 2);
        assert_eq!(game.board[7][7], BLACK);
        assert_eq!(game.moves[1].stone, WHITE);
    }

    #[test]
    fn occupied_cell_is_rejected() {
        let mut game = Game::new();
        game.place_human(7, 7).unwrap();
        assert!(game.place_human(7, 7).is_err());
        assert_eq!(game.moves.len(), 2);
    }

    #[test]
    fn ai_takes_an_immediate_win() {
        let mut board = [[EMPTY; SIZE]; SIZE];
        board[7][3..7].fill(WHITE);
        board[10][10] = BLACK;
        let (row, col) = choose_ai_move(&board, &[]).unwrap();
        assert_eq!(row, 7);
        assert!(col == 2 || col == 7, "应落在四连的端点，实际 {col}");
    }

    #[test]
    fn ai_blocks_an_immediate_human_win() {
        let mut board = [[EMPTY; SIZE]; SIZE];
        board[4][4..8].fill(BLACK);
        board[10][10] = WHITE;
        let (row, col) = choose_ai_move(&board, &[]).unwrap();
        assert_eq!(row, 4);
        assert!(col == 3 || col == 8, "应封堵四连的端点，实际 {col}");
    }

    #[test]
    fn undo_removes_human_and_ai_moves() {
        let mut game = Game::new();
        game.place_human(7, 7).unwrap();
        let removed = game.undo().unwrap();
        assert_eq!(removed.stone, BLACK);
        assert!(game.moves.is_empty());
        assert!(game.board.iter().flatten().all(|&cell| cell == EMPTY));
        assert_eq!(game.outcome, Outcome::Playing);
    }

    #[test]
    fn resign_ends_the_game_once() {
        let mut game = Game::new();
        assert!(game.resign());
        assert_eq!(game.outcome, Outcome::WhiteWon);
        assert!(game.resigned);
        assert!(!game.resign());
        assert!(game.place_human(7, 7).is_err());
    }
}
