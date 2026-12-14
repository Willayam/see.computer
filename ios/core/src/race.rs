use std::time::{Duration, Instant};

use crate::cloud::{Miss, Outcome, Report, CLOUD_BUDGET};
use crate::engine::{EngineError, JobId};
use crate::text::{stray_letter, Text};

type LocalResult = Result<Option<Text>, EngineError>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Take {
    pub job: JobId,
    pub utterance: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Local,
    Cloud,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Wait,
    Deliver {
        job: JobId,
        result: LocalResult,
        source: Source,
        comparison: Option<Comparison>,
    },
    Compare(Comparison),
}

#[derive(Debug, PartialEq)]
pub struct Comparison {
    pub job: JobId,
    pub source: Source,
    pub text: Text,
    pub elapsed: Duration,
    /// How long the delivered engine took, without the time its result was held.
    pub delivered: Duration,
}

#[derive(Default)]
pub enum Race {
    #[default]
    Idle,
    Both {
        take: Take,
        since: Instant,
    },
    LocalOnly {
        job: JobId,
    },
    Holding {
        take: Take,
        since: Instant,
        local: LocalResult,
        elapsed: Duration,
    },
    Trailing {
        take: Take,
        since: Instant,
        waiting: Source,
        delivered: Duration,
    },
}

impl Race {
    pub fn begin(&mut self) {
        if !matches!(self, Self::Trailing { .. }) {
            self.cancel();
        }
    }

    pub fn finish(&mut self, take: Take, live: bool, since: Instant) {
        *self = if live {
            Self::Both { take, since }
        } else {
            Self::LocalOnly { job: take.job }
        };
    }

    pub fn local(&mut self, job: JobId, result: LocalResult, now: Instant) -> Action {
        match *self {
            Self::Both { take, since } if take.job == job => {
                if now < since + CLOUD_BUDGET {
                    *self = Self::Holding {
                        take,
                        since,
                        local: result,
                        elapsed: now.duration_since(since),
                    };
                    Action::Wait
                } else {
                    *self = Self::Trailing {
                        take,
                        since,
                        waiting: Source::Cloud,
                        delivered: now.duration_since(since),
                    };
                    Self::delivery(job, result, Source::Local, None)
                }
            }
            Self::LocalOnly { job: pending } if pending == job => {
                *self = Self::Idle;
                Self::delivery(job, result, Source::Local, None)
            }
            Self::Trailing {
                take,
                since,
                waiting: Source::Local,
                delivered,
            } if take.job == job => {
                *self = Self::Idle;
                match result {
                    Ok(Some(text)) => Action::Compare(Comparison {
                        job,
                        source: Source::Local,
                        text,
                        elapsed: now.duration_since(since),
                        delivered,
                    }),
                    _ => Action::Wait,
                }
            }
            _ => Action::Wait,
        }
    }

    pub fn cloud(&mut self, utterance: u64, report: &mut Report, now: Instant) -> Action {
        if matches!(&report.outcome, Outcome::Text(text)
            if text.as_str().trim().is_empty() || stray_letter(text.as_str()))
        {
            report.outcome = Outcome::Missed(Miss::Empty);
        }
        let take = match *self {
            Self::Trailing {
                take,
                since,
                waiting: Source::Cloud,
                delivered,
            } if take.utterance == utterance => {
                *self = Self::Idle;
                return match &report.outcome {
                    Outcome::Text(text) => Action::Compare(Comparison {
                        job: take.job,
                        source: Source::Cloud,
                        text: text.clone(),
                        elapsed: now.duration_since(since),
                        delivered,
                    }),
                    Outcome::Missed(_) => Action::Wait,
                };
            }
            Self::Both { take, .. } | Self::Holding { take, .. } if take.utterance == utterance => {
                take
            }
            _ => return Action::Wait,
        };
        match &report.outcome {
            Outcome::Text(text) => {
                let comparison = match std::mem::take(self) {
                    Self::Holding {
                        since,
                        local: Ok(Some(text)),
                        elapsed,
                        ..
                    } => Some(Comparison {
                        job: take.job,
                        source: Source::Local,
                        text,
                        elapsed,
                        delivered: now.duration_since(since),
                    }),
                    Self::Both { since, .. } => {
                        *self = Self::Trailing {
                            take,
                            since,
                            waiting: Source::Local,
                            delivered: now.duration_since(since),
                        };
                        None
                    }
                    _ => None,
                };
                Self::delivery(take.job, Ok(Some(text.clone())), Source::Cloud, comparison)
            }
            Outcome::Missed(_) => {
                match std::mem::replace(self, Self::LocalOnly { job: take.job }) {
                    Self::Holding { local, .. } => {
                        *self = Self::Idle;
                        Self::delivery(take.job, local, Source::Local, None)
                    }
                    _ => Action::Wait,
                }
            }
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        match *self {
            Self::Holding { since, .. } => Some(since + CLOUD_BUDGET),
            _ => None,
        }
    }

    pub fn tick(&mut self, now: Instant) -> Action {
        match *self {
            Self::Holding {
                take,
                since,
                elapsed,
                ..
            } if now >= since + CLOUD_BUDGET => {
                let trailing = Self::Trailing {
                    take,
                    since,
                    waiting: Source::Cloud,
                    delivered: elapsed,
                };
                match std::mem::replace(self, trailing) {
                    Self::Holding { local, .. } => {
                        Self::delivery(take.job, local, Source::Local, None)
                    }
                    _ => Action::Wait,
                }
            }
            _ => Action::Wait,
        }
    }

    pub fn cancel(&mut self) {
        *self = Self::Idle;
    }

    fn delivery(
        job: JobId,
        result: LocalResult,
        source: Source,
        comparison: Option<Comparison>,
    ) -> Action {
        Action::Deliver {
            job,
            result,
            source,
            comparison,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAKE: Take = Take {
        job: JobId(2),
        utterance: 3,
    };
    const NEXT: Take = Take {
        job: JobId(3),
        utterance: 5,
    };

    fn text() -> LocalResult {
        Ok(Text::parse("zulvex"))
    }

    fn fail() -> LocalResult {
        Err(EngineError::Inference("fixture".to_owned()))
    }

    fn report(outcome: Outcome) -> Report {
        Report {
            outcome,
            open_ms: None,
            ready_ms: None,
            reply_ms: None,
        }
    }

    fn cloud(raw: &str) -> Report {
        report(Outcome::Text(Text::literal(raw.to_owned())))
    }

    fn received(take: Take, source: Source, result: LocalResult) -> Action {
        Action::Deliver {
            job: take.job,
            source,
            result,
            comparison: None,
        }
    }

    #[test]
    fn cloud_winning_before_local_compares_when_local_arrives() {
        let since = Instant::now();
        let elapsed = Duration::from_millis(100);
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
            received(TAKE, Source::Cloud, text())
        );
        race.begin();
        assert_eq!(race.local(NEXT.job, text(), since + elapsed), Action::Wait);
        assert_eq!(
            race.local(TAKE.job, text(), since + elapsed),
            Action::Compare(Comparison {
                job: TAKE.job,
                source: Source::Local,
                text: text().unwrap().unwrap(),
                elapsed,
                delivered: Duration::ZERO,
            })
        );
        assert_eq!(race.local(TAKE.job, text(), since + elapsed), Action::Wait);
    }

    #[test]
    fn cloud_winning_during_the_local_hold_compares_the_held_result() {
        let since = Instant::now();
        let elapsed = Duration::from_millis(100);
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(race.local(TAKE.job, text(), since + elapsed), Action::Wait);
        let delivered = Duration::from_millis(200);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since + delivered),
            Action::Deliver {
                job: TAKE.job,
                source: Source::Cloud,
                result: text(),
                comparison: Some(Comparison {
                    job: TAKE.job,
                    source: Source::Local,
                    text: text().unwrap().unwrap(),
                    elapsed,
                    delivered,
                }),
            }
        );
        assert_eq!(race.local(TAKE.job, text(), since + elapsed), Action::Wait);
    }

    #[test]
    fn local_does_not_wait_if_cloud_is_not_live() {
        let since = Instant::now();
        let mut race = Race::default();
        race.finish(TAKE, false, since);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
            Action::Wait
        );
        assert_eq!(
            race.local(TAKE.job, text(), since),
            received(TAKE, Source::Local, text())
        );
    }

    #[test]
    fn a_cloud_miss_uses_local_as_soon_as_it_exists() {
        let since = Instant::now();
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(
            race.cloud(
                TAKE.utterance,
                &mut report(Outcome::Missed(Miss::NotReady)),
                since
            ),
            Action::Wait
        );
        assert_eq!(
            race.local(TAKE.job, text(), since),
            received(TAKE, Source::Local, text())
        );
        race.finish(NEXT, true, since);
        assert_eq!(race.local(NEXT.job, text(), since), Action::Wait);
        assert_eq!(
            race.cloud(
                NEXT.utterance,
                &mut report(Outcome::Missed(Miss::Closed)),
                since
            ),
            received(NEXT, Source::Local, text())
        );
    }

    #[test]
    fn invalid_cloud_text_counts_as_a_miss() {
        let since = Instant::now();
        let mut race = Race::default();
        for raw in ["", " ", "Q."] {
            race.finish(TAKE, true, since);
            assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
            let mut report = cloud(raw);
            assert_eq!(
                race.cloud(TAKE.utterance, &mut report, since),
                received(TAKE, Source::Local, text())
            );
            assert_eq!(report.outcome.label(), "empty");
        }
    }

    #[test]
    fn early_local_waits_only_until_finish_budget() {
        let since = Instant::now();
        let deadline = since + CLOUD_BUDGET;
        let ready = Duration::from_millis(100);
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(race.local(TAKE.job, text(), since + ready), Action::Wait);
        assert_eq!(race.deadline(), Some(deadline));
        assert_eq!(race.tick(deadline - Duration::from_millis(1)), Action::Wait);
        assert_eq!(race.tick(deadline), received(TAKE, Source::Local, text()));
        let elapsed = CLOUD_BUDGET + Duration::from_millis(1);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since + elapsed),
            Action::Compare(Comparison {
                job: TAKE.job,
                source: Source::Cloud,
                text: text().unwrap().unwrap(),
                elapsed,
                delivered: ready,
            })
        );
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
            Action::Wait
        );
        assert_eq!(race.deadline(), None);
    }

    #[test]
    fn local_arriving_at_or_after_the_deadline_delivers_immediately() {
        let since = Instant::now();
        let mut race = Race::default();
        for delay in [CLOUD_BUDGET, CLOUD_BUDGET + Duration::from_millis(1)] {
            race.finish(TAKE, true, since);
            assert_eq!(
                race.local(TAKE.job, text(), since + delay),
                received(TAKE, Source::Local, text())
            );
            assert_eq!(
                race.cloud(TAKE.utterance, &mut cloud("zulvex"), since + delay),
                Action::Compare(Comparison {
                    job: TAKE.job,
                    source: Source::Cloud,
                    text: text().unwrap().unwrap(),
                    elapsed: delay,
                    delivered: delay,
                })
            );
        }
    }

    #[test]
    fn a_missed_trailing_cloud_ends_the_race_without_a_comparison() {
        let since = Instant::now();
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        assert_eq!(
            race.tick(since + CLOUD_BUDGET),
            received(TAKE, Source::Local, text())
        );
        assert_eq!(
            race.cloud(
                TAKE.utterance,
                &mut report(Outcome::Missed(Miss::Timeout)),
                since
            ),
            Action::Wait
        );
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
            Action::Wait
        );
    }

    #[test]
    fn finishing_or_cancelling_clears_a_trailing_comparison() {
        let since = Instant::now();
        let mut race = Race::default();
        for finish in [false, true] {
            race.finish(TAKE, true, since);
            assert_eq!(
                race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
                received(TAKE, Source::Cloud, text())
            );
            if finish {
                race.finish(NEXT, true, since);
            } else {
                race.cancel();
            }
            assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        }
    }

    #[test]
    fn local_failure_can_be_rescued_until_the_deadline() {
        let since = Instant::now();
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(race.local(TAKE.job, fail(), since), Action::Wait);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
            received(TAKE, Source::Cloud, text())
        );
        race.finish(NEXT, true, since);
        assert_eq!(race.local(NEXT.job, fail(), since), Action::Wait);
        assert_eq!(
            race.tick(since + CLOUD_BUDGET),
            received(NEXT, Source::Local, fail())
        );
    }

    #[test]
    fn cancellation_and_late_results_do_not_affect_the_next_take() {
        let since = Instant::now();
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        race.cancel();
        assert_eq!(race.tick(since + CLOUD_BUDGET), Action::Wait);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
            Action::Wait
        );
        assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        race.finish(NEXT, true, since);
        assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex"), since),
            Action::Wait
        );
        assert_eq!(
            race.cloud(NEXT.utterance, &mut cloud("zulvex"), since),
            received(NEXT, Source::Cloud, text())
        );
    }
}
