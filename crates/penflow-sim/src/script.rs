//! JSON scenario scripts for the fake tablet.
//!
//! A script is a JSON array of steps:
//!
//! ```json
//! [
//!   {"pen": "hover", "x": 0.5, "y": 0.5},
//!   {"pen": "hover", "x": 0.5, "y": 0.5, "buttons": 1},
//!   {"stroke": [[0.4, 0.4], [0.6, 0.6]], "steps": 20, "p": 0.6, "interval_ms": 4},
//!   {"pen": "leave", "x": 0.6, "y": 0.6, "buttons": 1},
//!   {"wait_ms": 50},
//!   {"touch": [[1, 0.2, 0.2]]},
//!   {"touch": []},
//!   {"disconnect": true}
//! ]
//! ```
//!
//! Pen phases: `hover`, `down`, `move`, `up`, `leave`. Buttons are the wire
//! bitmask (1 = barrel 1, 2 = barrel 2, 4 = tertiary). `tool: 1` is the
//! eraser end. A `stroke` expands to down → moves → up at evenly spaced
//! points, with `buttons` held throughout.

use std::time::Duration;

use serde::Deserialize;

use crate::tablet::{phase, FakeTablet};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Step {
    Pen {
        pen: PenPhase,
        x: f32,
        y: f32,
        #[serde(default)]
        p: f32,
        #[serde(default)]
        buttons: u8,
        #[serde(default)]
        tool: u8,
        #[serde(default)]
        tilt: (f32, f32),
    },
    Stroke {
        stroke: [[f32; 2]; 2],
        #[serde(default = "default_steps")]
        steps: u32,
        #[serde(default = "default_pressure")]
        p: f32,
        #[serde(default)]
        buttons: u8,
        #[serde(default = "default_interval")]
        interval_ms: u64,
    },
    Touch {
        touch: Vec<(u8, f32, f32)>,
    },
    Wait {
        wait_ms: u64,
    },
    Disconnect {
        disconnect: bool,
    },
    Goodbye {
        goodbye: bool,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PenPhase {
    Hover,
    Down,
    Move,
    Up,
    Leave,
}

impl PenPhase {
    pub fn wire(self) -> u8 {
        match self {
            PenPhase::Hover => phase::HOVER,
            PenPhase::Down => phase::DOWN,
            PenPhase::Move => phase::MOVE,
            PenPhase::Up => phase::UP,
            PenPhase::Leave => phase::LEAVE,
        }
    }
}

fn default_steps() -> u32 {
    10
}
fn default_pressure() -> f32 {
    0.5
}
fn default_interval() -> u64 {
    4
}

/// Parse a script file's contents.
pub fn parse(json: &str) -> Result<Vec<Step>, String> {
    serde_json::from_str(json).map_err(|e| format!("script: {e}"))
}

/// Play a script. Returns once the last step ran; a `disconnect` or
/// `goodbye` step consumes the tablet and ends playback.
pub async fn play(mut tablet: FakeTablet, steps: &[Step]) -> std::io::Result<()> {
    for step in steps {
        match step {
            Step::Pen {
                pen,
                x,
                y,
                p,
                buttons,
                tool,
                tilt,
            } => {
                tablet
                    .pen(pen.wire(), *x, *y, *p, *buttons, *tool, *tilt)
                    .await?
            }
            Step::Stroke {
                stroke: [[x0, y0], [x1, y1]],
                steps,
                p,
                buttons,
                interval_ms,
            } => {
                let n = (*steps).max(1);
                for i in 0..=n {
                    let t = i as f32 / n as f32;
                    let (x, y) = (x0 + (x1 - x0) * t, y0 + (y1 - y0) * t);
                    let ph = if i == 0 { phase::DOWN } else { phase::MOVE };
                    tablet.pen(ph, x, y, *p, *buttons, 0, (0.0, 0.0)).await?;
                    tokio::time::sleep(Duration::from_millis(*interval_ms)).await;
                }
                tablet
                    .pen(phase::UP, *x1, *y1, 0.0, *buttons, 0, (0.0, 0.0))
                    .await?;
            }
            Step::Touch { touch } => tablet.touch(touch).await?,
            Step::Wait { wait_ms } => tokio::time::sleep(Duration::from_millis(*wait_ms)).await,
            Step::Disconnect { .. } => {
                tablet.drop_connection().await;
                return Ok(());
            }
            Step::Goodbye { .. } => return tablet.goodbye().await,
        }
    }
    tablet.drop_connection().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_documented_example() {
        let steps = parse(
            r#"[
              {"pen": "hover", "x": 0.5, "y": 0.5},
              {"pen": "hover", "x": 0.5, "y": 0.5, "buttons": 1},
              {"stroke": [[0.4, 0.4], [0.6, 0.6]], "steps": 20, "p": 0.6, "interval_ms": 4},
              {"pen": "leave", "x": 0.6, "y": 0.6, "buttons": 1},
              {"wait_ms": 50},
              {"touch": [[1, 0.2, 0.2]]},
              {"touch": []},
              {"disconnect": true}
            ]"#,
        )
        .unwrap();
        assert_eq!(steps.len(), 8);
        assert!(matches!(
            steps[0],
            Step::Pen {
                pen: PenPhase::Hover,
                ..
            }
        ));
        assert!(matches!(steps[2], Step::Stroke { steps: 20, .. }));
        assert!(matches!(steps[7], Step::Disconnect { .. }));
    }
}
