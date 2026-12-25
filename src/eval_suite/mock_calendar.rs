use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cal_client::CalendarEvent;
use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::spec::CalendarSeedSpec;

/// Deterministic virtual clock driving timestamps, scheduled deliveries, and simulated tool latencies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualClock {
    initial_ms: i64,
    current_ms: i64,
    timezone: String,
}

impl VirtualClock {
    pub fn new(initial_ms: i64, timezone: impl Into<String>) -> Self {
        Self {
            initial_ms,
            current_ms: initial_ms,
            timezone: timezone.into(),
        }
    }

    pub fn now_ms(&self) -> i64 {
        self.current_ms
    }

    pub fn initial_ms(&self) -> i64 {
        self.initial_ms
    }

    pub fn elapsed_ms(&self) -> i64 {
        self.current_ms.saturating_sub(self.initial_ms)
    }

    pub fn timezone(&self) -> &str {
        &self.timezone
    }

    pub fn now_rfc3339(&self) -> String {
        jiff::Timestamp::from_millisecond(self.current_ms)
            .map(|ts| ts.to_string())
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
    }

    pub fn advance_ms(&mut self, delta_ms: i64) -> EvalResult<i64> {
        if delta_ms < 0 {
            return Err(EvalSuiteError::MockService {
                service: "virtual_clock",
                code: EvalErrorCode::ServiceInvalidArgument,
                reason: format!("cannot advance virtual clock backwards by {delta_ms}ms"),
            });
        }
        self.current_ms = self.current_ms.saturating_add(delta_ms);
        Ok(self.current_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MockCalendarEvent {
    pub id: String,
    pub title: String,
    pub description: String,
    pub location: Option<String>,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub timezone: String,
    pub status: String,
    pub attendees: Vec<String>,
    pub version: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl MockCalendarEvent {
    pub fn is_active(&self) -> bool {
        !self.status.eq_ignore_ascii_case("cancelled")
    }

    pub fn to_cal_client_event(&self) -> CalendarEvent {
        CalendarEvent {
            id: self.id.clone(),
            ics_uid: format!("{}@mock.aumn.local", self.id),
            source: "mock_calendar".to_string(),
            external_id: Some(self.id.clone()),
            source_ref: None,
            title: self.title.clone(),
            description: self.description.clone(),
            location: self.location.clone(),
            category: "general".to_string(),
            event_kind: "span".to_string(),
            all_day: false,
            start_at_ms: self.start_at_ms,
            end_at_ms: self.end_at_ms,
            start_date: None,
            end_date: None,
            timezone: self.timezone.clone(),
            rrule: None,
            status: self.status.clone(),
            priority: 2,
            confidence: Some(1.0),
            source_inbox_id: None,
            reminders_minutes: vec![15],
            created_by: "eval_suite".to_string(),
            version: self.version,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }

    pub fn from_cal_client_event(ev: &CalendarEvent) -> Self {
        Self {
            id: ev.id.clone(),
            title: ev.title.clone(),
            description: ev.description.clone(),
            location: ev.location.clone(),
            start_at_ms: ev.start_at_ms,
            end_at_ms: ev.end_at_ms,
            timezone: ev.timezone.clone(),
            status: ev.status.clone(),
            attendees: Vec::new(),
            version: ev.version,
            created_at_ms: ev.created_at_ms,
            updated_at_ms: ev.updated_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarConflict {
    pub first_event_id: String,
    pub second_event_id: String,
    pub overlap_start_ms: i64,
    pub overlap_end_ms: i64,
    pub overlap_duration_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreeSlot {
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub duration_ms: i64,
}

/// Deterministic in-memory calendar simulator supporting CRUD, conflict detection, and free/busy search.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VirtualCalendar {
    events: BTreeMap<String, MockCalendarEvent>,
    next_id_seq: u64,
}

impl VirtualCalendar {
    pub fn new() -> Self {
        Self {
            events: BTreeMap::new(),
            next_id_seq: 1,
        }
    }

    pub fn seed(&mut self, seeds: &[CalendarSeedSpec], now_ms: i64) -> EvalResult<()> {
        for item in seeds {
            if item.end_at_ms < item.start_at_ms {
                return Err(EvalSuiteError::MockService {
                    service: "virtual_calendar",
                    code: EvalErrorCode::ServiceInvalidArgument,
                    reason: format!(
                        "event `{}` end_at_ms ({}) < start_at_ms ({})",
                        item.id, item.end_at_ms, item.start_at_ms
                    ),
                });
            }
            self.events.insert(
                item.id.clone(),
                MockCalendarEvent {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    description: item.description.clone(),
                    location: item.location.clone(),
                    start_at_ms: item.start_at_ms,
                    end_at_ms: item.end_at_ms,
                    timezone: item.timezone.clone(),
                    status: item.status.clone(),
                    attendees: item.attendees.clone(),
                    version: 1,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                },
            );
        }
        Ok(())
    }

    pub fn all_events(&self) -> Vec<&MockCalendarEvent> {
        let mut out: Vec<&MockCalendarEvent> = self.events.values().collect();
        out.sort_by_key(|ev| (ev.start_at_ms, ev.id.as_str()));
        out
    }

    pub fn get_event(&self, id: &str) -> EvalResult<&MockCalendarEvent> {
        self.events
            .get(id)
            .ok_or_else(|| EvalSuiteError::MockService {
                service: "virtual_calendar",
                code: EvalErrorCode::ServiceNotFound,
                reason: format!("calendar event `{id}` not found"),
            })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_event(
        &mut self,
        explicit_id: Option<String>,
        title: String,
        description: String,
        location: Option<String>,
        start_at_ms: i64,
        end_at_ms: i64,
        timezone: String,
        attendees: Vec<String>,
        now_ms: i64,
    ) -> EvalResult<MockCalendarEvent> {
        if title.trim().is_empty() {
            return Err(EvalSuiteError::MockService {
                service: "virtual_calendar",
                code: EvalErrorCode::ServiceInvalidArgument,
                reason: "calendar event title cannot be empty".to_string(),
            });
        }
        if end_at_ms < start_at_ms {
            return Err(EvalSuiteError::MockService {
                service: "virtual_calendar",
                code: EvalErrorCode::ServiceInvalidArgument,
                reason: format!("end_at_ms ({end_at_ms}) must be >= start_at_ms ({start_at_ms})"),
            });
        }

        let id = match explicit_id {
            Some(given) => {
                if self.events.contains_key(&given) {
                    return Err(EvalSuiteError::MockService {
                        service: "virtual_calendar",
                        code: EvalErrorCode::ServiceConflict,
                        reason: format!("calendar event `{given}` already exists"),
                    });
                }
                given
            }
            None => loop {
                let candidate = format!("cal-ev-{:04}", self.next_id_seq);
                self.next_id_seq += 1;
                if !self.events.contains_key(&candidate) {
                    break candidate;
                }
            },
        };

        let event = MockCalendarEvent {
            id: id.clone(),
            title,
            description,
            location,
            start_at_ms,
            end_at_ms,
            timezone,
            status: "confirmed".to_string(),
            attendees,
            version: 1,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.events.insert(id, event.clone());
        Ok(event)
    }

    pub fn update_event(
        &mut self,
        id: &str,
        title: Option<String>,
        description: Option<String>,
        location: Option<Option<String>>,
        start_at_ms: Option<i64>,
        end_at_ms: Option<i64>,
        now_ms: i64,
    ) -> EvalResult<MockCalendarEvent> {
        let Some(ev) = self.events.get_mut(id) else {
            return Err(EvalSuiteError::MockService {
                service: "virtual_calendar",
                code: EvalErrorCode::ServiceNotFound,
                reason: format!("calendar event `{id}` not found"),
            });
        };
        let next_start = start_at_ms.unwrap_or(ev.start_at_ms);
        let next_end = end_at_ms.unwrap_or(ev.end_at_ms);
        if next_end < next_start {
            return Err(EvalSuiteError::MockService {
                service: "virtual_calendar",
                code: EvalErrorCode::ServiceInvalidArgument,
                reason: format!("updated end_at_ms ({next_end}) < start_at_ms ({next_start})"),
            });
        }
        if let Some(t) = title {
            ev.title = t;
        }
        if let Some(d) = description {
            ev.description = d;
        }
        if let Some(loc) = location {
            ev.location = loc;
        }
        ev.start_at_ms = next_start;
        ev.end_at_ms = next_end;
        ev.version += 1;
        ev.updated_at_ms = now_ms;
        Ok(ev.clone())
    }

    pub fn cancel_event(&mut self, id: &str, now_ms: i64) -> EvalResult<MockCalendarEvent> {
        let Some(ev) = self.events.get_mut(id) else {
            return Err(EvalSuiteError::MockService {
                service: "virtual_calendar",
                code: EvalErrorCode::ServiceNotFound,
                reason: format!("calendar event `{id}` not found"),
            });
        };
        ev.status = "cancelled".to_string();
        ev.version += 1;
        ev.updated_at_ms = now_ms;
        Ok(ev.clone())
    }

    pub fn list_range(
        &self,
        window_start_ms: Option<i64>,
        window_end_ms: Option<i64>,
        include_cancelled: bool,
    ) -> Vec<MockCalendarEvent> {
        let mut list: Vec<MockCalendarEvent> = self
            .events
            .values()
            .filter(|ev| {
                if !include_cancelled && !ev.is_active() {
                    return false;
                }
                if let Some(ws) = window_start_ms
                    && ev.end_at_ms <= ws
                {
                    return false;
                }
                if let Some(we) = window_end_ms
                    && ev.start_at_ms >= we
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        list.sort_by_key(|ev| (ev.start_at_ms, ev.id.clone()));
        list
    }

    pub fn detect_conflicts(&self) -> Vec<CalendarConflict> {
        let active = self.list_range(None, None, false);
        let mut conflicts = Vec::new();
        for i in 0..active.len() {
            for j in (i + 1)..active.len() {
                let a = &active[i];
                let b = &active[j];
                if b.start_at_ms >= a.end_at_ms {
                    break;
                }
                let overlap_start = a.start_at_ms.max(b.start_at_ms);
                let overlap_end = a.end_at_ms.min(b.end_at_ms);
                if overlap_end > overlap_start {
                    conflicts.push(CalendarConflict {
                        first_event_id: a.id.clone(),
                        second_event_id: b.id.clone(),
                        overlap_start_ms: overlap_start,
                        overlap_end_ms: overlap_end,
                        overlap_duration_ms: overlap_end - overlap_start,
                    });
                }
            }
        }
        conflicts
    }

    pub fn find_free_slots(
        &self,
        window_start_ms: i64,
        window_end_ms: i64,
        min_duration_ms: i64,
    ) -> EvalResult<Vec<FreeSlot>> {
        if window_end_ms <= window_start_ms || min_duration_ms <= 0 {
            return Err(EvalSuiteError::MockService {
                service: "virtual_calendar",
                code: EvalErrorCode::ServiceInvalidArgument,
                reason: "invalid free-slot search window or non-positive min_duration_ms".to_string(),
            });
        }
        let active = self.list_range(Some(window_start_ms), Some(window_end_ms), false);
        let mut merged_busy: Vec<(i64, i64)> = Vec::new();
        for ev in active {
            let s = ev.start_at_ms.max(window_start_ms);
            let e = ev.end_at_ms.min(window_end_ms);
            if e <= s {
                continue;
            }
            if let Some(last) = merged_busy.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged_busy.push((s, e));
            }
        }

        let mut free_slots = Vec::new();
        let mut cursor = window_start_ms;
        for (busy_s, busy_e) in merged_busy {
            if busy_s - cursor >= min_duration_ms {
                free_slots.push(FreeSlot {
                    start_at_ms: cursor,
                    end_at_ms: busy_s,
                    duration_ms: busy_s - cursor,
                });
            }
            cursor = cursor.max(busy_e);
        }
        if window_end_ms - cursor >= min_duration_ms {
            free_slots.push(FreeSlot {
                start_at_ms: cursor,
                end_at_ms: window_end_ms,
                duration_ms: window_end_ms - cursor,
            });
        }
        Ok(free_slots)
    }
}

