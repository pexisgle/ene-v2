//! The prompt a turn asks its model with, fitted to the model's context.

use crate::conversation::{Message, Role};

#[derive(Debug)]
pub struct Prompt<'a> {
    pub system: &'a str,
    pub summary: &'a str,
    pub history: &'a [Message],
    pub dynamic: &'a str,
    pub input: &'a str,
}

impl Message {
    pub fn prompt_tokens(&self) -> usize {
        self.text.chars().count() + 16
    }
}

impl<'a> Prompt<'a> {
    /// The tokens the prompt spends before any history: its system text, the
    /// summary, the dynamic context, the input and the message framing.
    pub fn fixed_tokens(&self) -> usize {
        self.system.chars().count()
            + self.summary.chars().count()
            + self.dynamic.chars().count()
            + self.input.chars().count()
            + 64
    }

    /// Estimates input tokens conservatively before provider usage is available.
    pub fn estimated_tokens(&self) -> usize {
        self.fixed_tokens()
            + self
                .history
                .iter()
                .map(Message::prompt_tokens)
                .sum::<usize>()
    }

    /// Drops the oldest history until the prompt fits `budget` tokens, or
    /// `None` when it does not fit without any.
    pub fn fit(mut self, budget: usize) -> Option<Self> {
        let mut total = self.fixed_tokens();
        if total > budget {
            return None;
        }
        let mut offset = self.history.len();
        for index in (0..self.history.len()).rev() {
            let message = &self.history[index];
            total += message.prompt_tokens();
            if total > budget {
                break;
            }
            // An action belongs to the turn it was made in, like the reply
            // around it: a history never starts on either of them.
            if !matches!(message.role, Role::Assistant | Role::Action) {
                offset = index;
            }
        }
        self.history = &self.history[offset..];
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ids a prompt keeps of `history`, whose messages are numbered from 1.
    fn kept(history: &[(Role, &str)], budget: usize) -> Option<Vec<String>> {
        let history: Vec<Message> = history
            .iter()
            .enumerate()
            .map(|(index, (role, text))| Message {
                id: (index + 1).to_string(),
                turn_id: String::new(),
                role: *role,
                text: (*text).to_owned(),
                time: 0,
            })
            .collect();
        let prompt = Prompt {
            system: "profile",
            summary: "",
            history: &history,
            dynamic: "now",
            input: "hello",
        };
        let fitted = prompt.fit(budget)?;
        Some(fitted.history.iter().map(|row| row.id.clone()).collect())
    }

    #[test]
    fn a_fitted_history_starts_where_a_turn_starts() {
        let history = [
            (Role::User, "start some work"),
            (Role::Assistant, "on it"),
            (Role::Action, "the call and its result"),
            (Role::User, "how is it going"),
            (Role::Assistant, "almost done"),
        ];
        let all = ["1", "2", "3", "4", "5"].map(str::to_owned).to_vec();
        assert_eq!(kept(&history, 1000), Some(all));
        // Room for the reply and the call before the last turn, but not for the
        // message that started them.
        assert_eq!(kept(&history, 200), Some(vec!["4".into(), "5".into()]));
    }

    #[test]
    fn history_is_measured_in_characters_not_bytes() {
        let (first, second) = ("あ".repeat(100), "い".repeat(50));
        let history = [(Role::User, first.as_str()), (Role::Assistant, &second)];
        assert_eq!(kept(&history, 300).map(|rows| rows.len()), Some(2));
    }

    #[test]
    fn a_prompt_that_does_not_fit_without_history_is_refused() {
        assert_eq!(kept(&[], 79), Some(Vec::new()));
        assert_eq!(kept(&[], 78), None);
    }
}
