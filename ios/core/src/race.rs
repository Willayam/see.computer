use std::time::Instant;

use crate::cloud::{Miss, Outcome, Report, CLOUD_BUDGET};
use crate::engine::{EngineError, JobId};
use crate::text::{stray_letter, Text};

type LocalResult = Result<Option<Text>, EngineError>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Take {
    pub job: JobId,
    pub utterance: u64,
}

#[derive(Debug, PartialEq, Eq)]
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
    },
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
    },
}

impl Race {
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
                    };
                    Action::Wait
                } else {
                    self.deliver(job, result, Source::Local)
                }
            }
            Self::LocalOnly { job: pending } if pending == job => {
                self.deliver(job, result, Source::Local)
            }
            _ => Action::Wait,
        }
    }

    pub fn cloud(&mut self, utterance: u64, report: &mut Report) -> Action {
        if matches!(&report.outcome, Outcome::Text(text)
            if text.as_str().trim().is_empty() || stray_letter(text.as_str()))
        {
            report.outcome = Outcome::Missed(Miss::Empty);
        }
        let take = match *self {
            Self::Both { take, .. } | Self::Holding { take, .. } if take.utterance == utterance => {
                take
            }
            _ => return Action::Wait,
        };
        match &report.outcome {
            Outcome::Text(text) => self.deliver(take.job, Ok(Some(text.clone())), Source::Cloud),
            Outcome::Missed(_) => self.use_local(take.job),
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
            Self::Holding { take, since, .. } if now >= since + CLOUD_BUDGET => {
                self.use_local(take.job)
            }
            _ => Action::Wait,
        }
    }

    pub fn cancel(&mut self) {
        *self = Self::Idle;
    }

    fn use_local(&mut self, job: JobId) -> Action {
        match std::mem::replace(self, Self::LocalOnly { job }) {
            Self::Holding { local, .. } => self.deliver(job, local, Source::Local),
            _ => Action::Wait,
        }
    }

    fn deliver(&mut self, job: JobId, result: LocalResult, source: Source) -> Action {
        *self = Self::Idle;
        Action::Deliver {
            job,
            result,
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
        }
    }

    #[test]
    fn cloud_can_win_before_or_during_the_local_hold() {
        let since = Instant::now();
        for hold in [false, true] {
            let mut race = Race::default();
            race.finish(TAKE, true, since);
            if hold {
                assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
            }
            assert_eq!(
                race.cloud(TAKE.utterance, &mut cloud("zulvex")),
                received(TAKE, Source::Cloud, text())
            );
            assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        }
    }

    #[test]
    fn local_does_not_wait_if_cloud_is_not_live() {
        let since = Instant::now();
        let mut race = Race::default();
        race.finish(TAKE, false, since);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex")),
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
            race.cloud(TAKE.utterance, &mut report(Outcome::Missed(Miss::NotReady))),
            Action::Wait
        );
        assert_eq!(
            race.local(TAKE.job, text(), since),
            received(TAKE, Source::Local, text())
        );
        race.finish(NEXT, true, since);
        assert_eq!(race.local(NEXT.job, text(), since), Action::Wait);
        assert_eq!(
            race.cloud(NEXT.utterance, &mut report(Outcome::Missed(Miss::Closed))),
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
                race.cloud(TAKE.utterance, &mut report),
                received(TAKE, Source::Local, text())
            );
            assert_eq!(report.outcome.label(), "empty");
        }
    }

    #[test]
    fn early_local_waits_only_until_finish_budget() {
        let since = Instant::now();
        let deadline = since + CLOUD_BUDGET;
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(
            race.local(TAKE.job, text(), since + Duration::from_millis(100)),
            Action::Wait
        );
        assert_eq!(race.deadline(), Some(deadline));
        assert_eq!(race.tick(deadline - Duration::from_millis(1)), Action::Wait);
        assert_eq!(race.tick(deadline), received(TAKE, Source::Local, text()));
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex")),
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
        }
    }

    #[test]
    fn local_failure_can_be_rescued_until_the_deadline() {
        let since = Instant::now();
        let mut race = Race::default();
        race.finish(TAKE, true, since);
        assert_eq!(race.local(TAKE.job, fail(), since), Action::Wait);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex")),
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
            race.cloud(TAKE.utterance, &mut cloud("zulvex")),
            Action::Wait
        );
        assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        race.finish(NEXT, true, since);
        assert_eq!(race.local(TAKE.job, text(), since), Action::Wait);
        assert_eq!(
            race.cloud(TAKE.utterance, &mut cloud("zulvex")),
            Action::Wait
        );
        assert_eq!(
            race.cloud(NEXT.utterance, &mut cloud("zulvex")),
            received(NEXT, Source::Cloud, text())
        );
    }
}
