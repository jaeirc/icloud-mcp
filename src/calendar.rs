use crate::{dav::Dav, lines::*};
use anyhow::{Context, Result, anyhow, bail};
use calcard::icalendar::{ICalendar, ICalendarProperty, ICalendarValue, dates::TimeOrDelta};
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const HOME: &str = "C:calendar-home-set";
const TYPE: &str = "text/calendar; charset=utf-8";

#[derive(Deserialize, schemars::JsonSchema, Default)]
pub struct EventFields {
    pub title: Option<String>,
    /// Inicio en hora local, p. ej. `2027-01-15T10:00`, o `2027-01-15` para todo el día
    pub start: Option<String>,
    /// Fin en el mismo formato. En eventos de todo el día es el último día, inclusive
    pub end: Option<String>,
    /// Zona horaria IANA, p. ej. `America/Santiago`. Por defecto, la del equipo
    pub timezone: Option<String>,
    /// Lugar. Texto vacío lo borra
    pub location: Option<String>,
    /// Notas. Texto vacío las borra
    pub notes: Option<String>,
    /// Regla RRULE, p. ej. `FREQ=WEEKLY;BYDAY=MO`. Texto vacío quita la repetición
    pub rrule: Option<String>,
}

pub fn local_tz() -> Tz {
    iana_time_zone::get_timezone().ok().and_then(|name| name.parse().ok()).unwrap_or(Tz::UTC)
}

fn timezone(name: Option<&str>) -> Result<Tz> {
    name.map_or(Ok(local_tz()), |n| n.parse().map_err(|_| anyhow!("zona horaria desconocida: {n}")))
}

enum When {
    Day(NaiveDate),
    Time(NaiveDateTime),
}

fn when(text: &str) -> Result<When> {
    if let Ok(day) = text.parse() {
        return Ok(When::Day(day));
    }
    ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
        .map(When::Time)
        .with_context(|| format!("fecha no válida: {text}; usa AAAA-MM-DDTHH:MM (sin desfase) o AAAA-MM-DD"))
}

fn resolve(time: NaiveDateTime, tz: Tz) -> Result<DateTime<Tz>> {
    tz.from_local_datetime(&time).earliest().with_context(|| format!("{time} no existe en {tz} por el cambio de hora"))
}

/// Líneas DTSTART y DTEND, más la zona que necesitan (si no es todo el día).
fn times(start: &str, end: &str, tz: Tz) -> Result<(String, String, Option<Tz>)> {
    match (when(start)?, when(end)?) {
        (When::Day(a), When::Day(b)) => {
            if b < a {
                bail!("el fin es anterior al inicio");
            }
            let b = b.succ_opt().context("fecha fuera de rango")?; // DTEND es exclusivo
            Ok((format!("DTSTART;VALUE=DATE:{}", a.format("%Y%m%d")), format!("DTEND;VALUE=DATE:{}", b.format("%Y%m%d")), None))
        }
        (When::Time(a), When::Time(b)) => {
            if resolve(b, tz)? < resolve(a, tz)? {
                bail!("el fin es anterior al inicio");
            }
            let f = "%Y%m%dT%H%M%S";
            if tz == Tz::UTC {
                return Ok((format!("DTSTART:{}Z", a.format(f)), format!("DTEND:{}Z", b.format(f)), None));
            }
            Ok((format!("DTSTART;TZID={tz}:{}", a.format(f)), format!("DTEND;TZID={tz}:{}", b.format(f)), Some(tz)))
        }
        _ => bail!("inicio y fin deben ser ambos fechas o ambos fechas con hora"),
    }
}

/// Bloque VTIMEZONE para que otros clientes interpreten el TZID.
fn vtimezone(tz: Tz, dtstart: &str) -> Vec<String> {
    let source = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:x\r\n{dtstart}\r\nRRULE:FREQ=YEARLY;COUNT=10\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let Ok(mut calendar) = ICalendar::parse(&source) else { return vec![] };
    calendar.add_missing_timezones();
    let lines = unfold(&calendar.to_string());
    let begin = lines.iter().position(|l| l == "BEGIN:VTIMEZONE");
    let end = lines.iter().position(|l| l == "END:VTIMEZONE");
    match (begin, end) {
        (Some(b), Some(e)) if lines[b..e].iter().any(|l| *l == format!("TZID:{tz}")) => lines[b..=e].to_vec(),
        _ => vec![],
    }
}

/// Índices de las propiedades directas del VEVENT principal (no de sus alarmas ni excepciones).
fn master(lines: &[String]) -> Result<(usize, usize, Vec<usize>)> {
    let mut start = 0;
    while let Some(begin) = lines[start..].iter().position(|l| l.eq_ignore_ascii_case("BEGIN:VEVENT")).map(|i| i + start) {
        let end = lines[begin..].iter().position(|l| l.eq_ignore_ascii_case("END:VEVENT")).context("evento dañado")? + begin;
        let mut depth = 0;
        let mut own = Vec::new();
        for (i, line) in lines.iter().enumerate().take(end).skip(begin + 1) {
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("BEGIN:") {
                depth += 1;
            } else if upper.starts_with("END:") {
                depth -= 1;
            } else if depth == 0 {
                own.push(i);
            }
        }
        if !own.iter().any(|&i| prop(&lines[i]).is_some_and(|p| p.name == "RECURRENCE-ID")) {
            return Ok((begin, end, own));
        }
        start = end + 1;
    }
    bail!("no encontré el evento principal")
}

fn value(lines: &[String], name: &str) -> Result<Option<String>> {
    let (_, _, own) = master(lines)?;
    Ok(own.into_iter().filter_map(|i| prop(&lines[i])).find(|p| p.name == name).map(|p| p.value.to_string()))
}

/// Reemplaza todas las propiedades `name` del evento principal; `None` las quita.
fn set(lines: &mut Vec<String>, name: &str, line: Option<String>) -> Result<()> {
    let (begin, _, own) = master(lines)?;
    for i in own.into_iter().rev() {
        if prop(&lines[i]).is_some_and(|p| p.name == name) {
            lines.remove(i);
        }
    }
    if let Some(line) = line {
        lines.insert(begin + 1, line);
    }
    Ok(())
}

fn apply(lines: &mut Vec<String>, fields: &EventFields) -> Result<()> {
    if let Some(title) = &fields.title {
        set(lines, "SUMMARY", Some(format!("SUMMARY:{}", escape(title))))?;
    }
    for (name, text) in [("LOCATION", &fields.location), ("DESCRIPTION", &fields.notes)] {
        if let Some(text) = text {
            set(lines, name, (!text.is_empty()).then(|| format!("{name}:{}", escape(text))))?;
        }
    }
    if let Some(rule) = &fields.rrule {
        let rule = single_line(rule).map_err(|e| anyhow!(e))?.trim_start_matches("RRULE:");
        if !rule.is_empty() && !rule.to_ascii_uppercase().contains("FREQ=") {
            bail!("la RRULE debe incluir FREQ=");
        }
        set(lines, "RRULE", (!rule.is_empty()).then(|| format!("RRULE:{rule}")))?;
    }
    match (&fields.start, &fields.end) {
        (Some(start), Some(end)) => {
            let (start, end, tz) = times(start, end, timezone(fields.timezone.as_deref())?)?;
            if let Some(tz) = tz
                && !lines.contains(&format!("TZID:{tz}"))
            {
                let block = vtimezone(tz, &start);
                let (begin, _, _) = master(lines)?;
                lines.splice(begin..begin, block);
            }
            set(lines, "DURATION", None)?;
            set(lines, "DTSTART", Some(start))?;
            set(lines, "DTEND", Some(end))?;
        }
        (None, None) if fields.timezone.is_none() => {}
        _ => bail!("para cambiar el horario indica inicio y fin juntos"),
    }
    Ok(())
}

fn stamp() -> String {
    Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

pub async fn calendars(dav: &Dav) -> Result<Vec<Value>> {
    let home = dav.home(HOME).await?.clone();
    Ok(dav
        .children(&home)
        .await?
        .into_iter()
        .filter(|r| r.types.iter().any(|t| t == "calendar"))
        .filter(|r| r.components.is_empty() || r.components.iter().any(|c| c == "VEVENT"))
        .map(|r| json!({"calendar_id": r.url.as_str(), "name": r.name}))
        .collect())
}

pub async fn events(dav: &Dav, calendar_id: Option<&str>, from: &str, to: &str, query: Option<&str>) -> Result<Value> {
    let tz = local_tz();
    let day = |text: &str| text.parse::<NaiveDate>().with_context(|| format!("fecha no válida: {text}; usa AAAA-MM-DD"));
    let last = day(to)?.succ_opt().context("fecha fuera de rango")?;
    let (from, to) = (resolve(day(from)?.into(), tz)?, resolve(last.into(), tz)?);
    if to <= from || to - from > Duration::days(400) {
        bail!("el rango debe ser de 1 a 400 días");
    }
    let calendars = calendars(dav).await?;
    let mut out = Vec::new();
    for calendar in &calendars {
        let id = calendar["calendar_id"].as_str().unwrap();
        if calendar_id.is_some_and(|wanted| wanted != id) {
            continue;
        }
        let f = "%Y%m%dT%H%M%SZ";
        let (a, b) = (from.to_utc().format(f).to_string(), to.to_utc().format(f).to_string());
        for resource in dav.events_between(&dav.url(id)?, &a, &b).await? {
            let Some(data) = &resource.data else { continue };
            for mut event in occurrences(data, tz, from, to) {
                event["event_id"] = json!(resource.url.as_str());
                event["calendar"] = calendar["name"].clone();
                out.push(event);
            }
        }
    }
    if let Some(query) = query.map(str::to_lowercase) {
        out.retain(|e| ["title", "location", "notes"].iter().any(|k| e[*k].as_str().is_some_and(|t| t.to_lowercase().contains(&query))));
    }
    out.sort_by(|a, b| a["start"].as_str().cmp(&b["start"].as_str()));
    let total = out.len();
    out.truncate(200);
    Ok(json!({"timezone": tz.name(), "total": total, "events": out}))
}

fn occurrences(data: &str, tz: Tz, from: DateTime<Tz>, to: DateTime<Tz>) -> Vec<Value> {
    let Ok(calendar) = ICalendar::parse(data) else {
        return vec![json!({"error": "evento con formato no válido"})];
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    // El límite cuenta desde el inicio de la serie, no desde `from`.
    for event in calendar.expand_dates(tz, 20_000).events {
        let start = event.start.with_timezone(&tz);
        let end = match event.end {
            TimeOrDelta::Time(end) => end.with_timezone(&tz),
            TimeOrDelta::Delta(delta) => start + delta,
        };
        if start >= to || (end <= from && start < from) || !seen.insert((event.comp_id, start)) {
            continue;
        }
        let Some(component) = calendar.components.get(event.comp_id as usize) else { continue };
        let text = |property| component.property(&property).and_then(|e| e.values.first()).and_then(|v| v.as_text());
        // Una fecha sin hora es un evento de todo el día.
        let all_day = component.property(&ICalendarProperty::Dtstart).and_then(|e| e.values.first()).is_some_and(
            |v| matches!(v, ICalendarValue::PartialDateTime(date) if date.hour.is_none()),
        );
        let (first, last) = if all_day {
            (start.format("%F").to_string(), (end - Duration::seconds(1)).max(start).format("%F").to_string())
        } else {
            (start.format("%FT%H:%M").to_string(), end.format("%FT%H:%M").to_string())
        };
        out.push(json!({
            "title": text(ICalendarProperty::Summary),
            "start": first,
            "end": last,
            "all_day": all_day,
            "location": text(ICalendarProperty::Location),
            "notes": text(ICalendarProperty::Description),
            "recurring": component.property(&ICalendarProperty::Rrule).is_some()
                || component.property(&ICalendarProperty::RecurrenceId).is_some(),
            "attendees": component.properties(&ICalendarProperty::Attendee).count(),
        }));
    }
    out
}

pub async fn create(dav: &Dav, calendar_id: &str, fields: &EventFields) -> Result<Value> {
    if fields.title.as_deref().unwrap_or("").is_empty() || fields.start.is_none() || fields.end.is_none() {
        bail!("faltan título, inicio o fin");
    }
    let uid = uuid::Uuid::new_v4().to_string().to_uppercase();
    let mut lines: Vec<String> = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//icloud-mcp//ES", "BEGIN:VEVENT"].map(String::from).into();
    lines.extend([format!("UID:{uid}"), format!("DTSTAMP:{}", stamp()), "END:VEVENT".into(), "END:VCALENDAR".into()]);
    apply(&mut lines, fields)?;
    let mut folder = dav.url(calendar_id)?;
    if !folder.path().ends_with('/') {
        folder.set_path(&format!("{}/", folder.path()));
    }
    let url = folder.join(&format!("{uid}.ics"))?;
    dav.put(&url, TYPE, fold(&lines), None).await?;
    Ok(json!({"created": true, "event_id": url.as_str()}))
}

pub struct Event {
    url: reqwest::Url,
    etag: String,
    lines: Vec<String>,
}

impl Event {
    pub async fn load(dav: &Dav, id: &str) -> Result<Self> {
        let url = dav.url(id)?;
        let (etag, data) = dav.get(&url).await?;
        let event = Self { url, etag, lines: unfold(&data) };
        master(&event.lines)?;
        Ok(event)
    }

    fn has(&self, name: &str) -> bool {
        self.lines.iter().filter_map(|l| prop(l)).any(|p| p.name == name)
    }

    /// Con invitados, iCloud les avisa de los cambios.
    pub fn has_attendees(&self) -> bool {
        self.has("ATTENDEE")
    }

    pub fn describe(&self) -> String {
        let get = |name| value(&self.lines, name).ok().flatten().map(|v| unescape(&v)).unwrap_or_default();
        let mut text = format!("Evento: {}\nInicio: {}", get("SUMMARY"), get("DTSTART"));
        if self.has("RRULE") || self.has("RECURRENCE-ID") {
            text += "\nSe repite: afecta a TODA la serie";
        }
        if self.has_attendees() {
            text += "\nTiene invitados: iCloud puede avisarles";
        }
        text
    }

    pub async fn update(mut self, dav: &Dav, fields: &EventFields) -> Result<Value> {
        if self.has("RECURRENCE-ID") && (fields.start.is_some() || fields.rrule.is_some()) {
            bail!("esta serie tiene ocurrencias modificadas; cambia su horario o repetición desde la app Calendario");
        }
        apply(&mut self.lines, fields)?;
        let sequence = value(&self.lines, "SEQUENCE")?.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0) + 1;
        set(&mut self.lines, "SEQUENCE", Some(format!("SEQUENCE:{sequence}")))?;
        set(&mut self.lines, "DTSTAMP", Some(format!("DTSTAMP:{}", stamp())))?;
        set(&mut self.lines, "LAST-MODIFIED", Some(format!("LAST-MODIFIED:{}", stamp())))?;
        dav.put(&self.url, TYPE, fold(&self.lines), Some(&self.etag)).await?;
        Ok(json!({"updated": true, "event_id": self.url.as_str()}))
    }

    pub async fn delete(self, dav: &Dav) -> Result<Value> {
        dav.delete(&self.url, &self.etag).await?;
        Ok(json!({"deleted": true}))
    }
}
