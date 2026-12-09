//! Text from the headset keyboard as key presses on the virtual keyboard:
//! the word being composed is typed at once and corrected (erased and
//! retyped) as it changes, so nothing waits for a space.

use headset_workspaces_protocol::TextOp;

#[derive(Default)]
pub struct TextRouter {
    /// The composed word as typed so far.
    typed: String,
}

impl TextRouter {
    /// Turns `ops` into key presses for `keys` (one batch per call).
    pub fn route(&mut self, ops: Vec<TextOp>, mut keys: impl FnMut(Vec<TextOp>)) {
        let mut batch = Vec::new();
        for op in ops {
            match op {
                TextOp::Preedit(t) => self.retype(&t, &mut batch),
                TextOp::Commit(t) => {
                    self.retype(&t, &mut batch);
                    self.typed.clear();
                }
                TextOp::Erase(t) => batch.push(TextOp::Backspace(t.chars().count() as u32)),
                op => batch.push(op),
            }
        }
        if !batch.is_empty() {
            keys(batch);
        }
    }

    /// Key presses that turn what was typed of the word into `new`.
    fn retype(&mut self, new: &str, out: &mut Vec<TextOp>) {
        let common = self
            .typed
            .chars()
            .zip(new.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let erase = self.typed.chars().count() - common;
        if erase > 0 {
            out.push(TextOp::Backspace(erase as u32));
        }
        let rest: String = new.chars().skip(common).collect();
        if !rest.is_empty() {
            out.push(TextOp::Type(rest));
        }
        self.typed = new.to_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composing_is_typed_and_corrected() {
        let mut r = TextRouter::default();
        let mut ops = Vec::new();
        r.route(
            vec![
                TextOp::Preedit("пр".into()),
                TextOp::Preedit("при".into()),
                TextOp::Preedit("прев".into()),
                TextOp::Commit("привет".into()),
                TextOp::Type(" ".into()),
                TextOp::Erase("ет ".into()),
                TextOp::Preedit("а".into()),
                TextOp::Preedit(String::new()),
            ],
            |b| ops.extend(b),
        );
        assert_eq!(
            ops,
            vec![
                TextOp::Type("пр".into()),
                TextOp::Type("и".into()),
                TextOp::Backspace(1),
                TextOp::Type("ев".into()),
                TextOp::Backspace(2),
                TextOp::Type("ивет".into()),
                TextOp::Type(" ".into()),
                TextOp::Backspace(3),
                TextOp::Type("а".into()),
                TextOp::Backspace(1),
            ]
        );
    }
}
