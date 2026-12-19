//! The admin UI's small rendered components (ADR-0054): the [`Tone`] every status maps into
//! (deployment states, health, [`CertState`] here; DNS verdicts and warnings where they are
//! defined), the [`Pill`] that shows one, the server-drawn [`Meter`] bar, the [`Load`] of a
//! resource meter with its tone, and how figures are written ([`Count`], [`PerMinute`],
//! [`Percent`], [`ByteUsage`], a size on disk as [`Bytes`] (`—` when unknown), the [`SpanTime`]
//! of a trace view, the [`Uptime`] of something running). Each renders its own markup in Askama templates (`HtmlSafe`, like [`Icon`]) and is
//! coloured by a class whose colours are the role tokens in `assets/hoster.css`, so no page
//! names a palette colour and nothing needs an inline `style=` under the CSP.

use std::fmt;
use std::time::{Duration, SystemTime};

use askama::filters::{Html, escape};

use super::icons::Icon;
use crate::health::HealthStatus;
use crate::stats::{Elapsed, Usage};
use crate::store::DeploymentState;

/// How a status reads at a glance; its `Display` is the CSS class suffix (`pill-ok`,
/// `meter-warn`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    /// Healthy, live, valid.
    Ok,
    /// Under way: deploying, issuing, renewing.
    Progress,
    /// Needs a look, but still working: degraded, expiring, a DNS mismatch.
    Warn,
    /// Broken: failed, rejected, crash looping.
    Fail,
    /// No judgement: unknown, not checked, superseded.
    #[default]
    Neutral,
}

impl Tone {
    /// The icon a pill of this tone shows.
    fn icon(self) -> Option<Icon> {
        match self {
            Tone::Ok => Some(Icon::Ok),
            Tone::Progress => Some(Icon::Pending),
            Tone::Warn => Some(Icon::Warning),
            Tone::Fail => Some(Icon::Failed),
            Tone::Neutral => None,
        }
    }

    /// A pill of this tone saying `text`.
    pub fn pill(self, text: impl fmt::Display) -> Pill {
        Pill {
            tone: self,
            text: text.to_string(),
            title: None,
        }
    }
}

impl fmt::Display for Tone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Tone::Ok => "ok",
            Tone::Progress => "progress",
            Tone::Warn => "warn",
            Tone::Fail => "fail",
            Tone::Neutral => "neutral",
        })
    }
}

impl From<DeploymentState> for Tone {
    fn from(state: DeploymentState) -> Self {
        use DeploymentState as S;
        match state {
            S::Live => Tone::Ok,
            S::LiveWithWarnings => Tone::Warn,
            S::Failed | S::Rejected => Tone::Fail,
            S::Noop | S::Superseded => Tone::Neutral,
            S::Received
            | S::Queued
            | S::Validating
            | S::Pulling
            | S::Starting
            | S::HealthChecking
            | S::Replacing
            | S::Switching
            | S::Draining
            | S::CleaningUp
            | S::Aborting => Tone::Progress,
        }
    }
}

impl From<HealthStatus> for Tone {
    fn from(status: HealthStatus) -> Self {
        match status {
            HealthStatus::Healthy => Tone::Ok,
            HealthStatus::Unhealthy | HealthStatus::CrashLooping => Tone::Fail,
            HealthStatus::Unknown => Tone::Neutral,
        }
    }
}

/// Where a host's certificate stands, as the certificate cells show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertState {
    /// None is served yet, and no attempt has failed.
    Pending,
    /// Served, with more than [`CertState::WARN_WITHIN`] left.
    Valid,
    /// Served, and expiring within [`CertState::WARN_WITHIN`].
    Expiring,
    /// Served, but no longer valid.
    Expired,
}

impl CertState {
    /// Certificates closer to expiry than this are flagged (renewal starts well before).
    pub const WARN_WITHIN: Duration = Duration::from_secs(14 * 24 * 60 * 60);

    /// Whether the certificate needs the operator's attention soon.
    pub fn is_flagged(self) -> bool {
        matches!(self, CertState::Expiring | CertState::Expired)
    }

    /// `text` as a pill in this state's tone; `None` for a valid certificate, whose cell is
    /// plain text.
    pub fn pill(self, text: impl fmt::Display) -> Option<Pill> {
        (self != CertState::Valid).then(|| Tone::from(self).pill(text))
    }
}

/// The state of a served certificate with `left` of its validity remaining.
impl From<Duration> for CertState {
    fn from(left: Duration) -> Self {
        if left.is_zero() {
            CertState::Expired
        } else if left < Self::WARN_WITHIN {
            CertState::Expiring
        } else {
            CertState::Valid
        }
    }
}

impl From<CertState> for Tone {
    fn from(state: CertState) -> Self {
        match state {
            CertState::Pending => Tone::Progress,
            CertState::Expired => Tone::Fail,
            CertState::Expiring => Tone::Warn,
            CertState::Valid => Tone::Ok,
        }
    }
}

/// A status pill: an icon and a short text in the tone's colour, on its tint. Build one with
/// [`Tone::pill`], or from a state that has a tone (`Pill::from(DeploymentState::Live)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pill {
    tone: Tone,
    text: String,
    /// A tooltip with the detail behind the status.
    title: Option<String>,
}

impl Pill {
    /// Texts longer than this many characters (a stack's failed-deploy flag) may wrap; shorter
    /// ones never break inside a table cell.
    const LONG: usize = 24;

    /// The same pill with a tooltip.
    pub fn title(mut self, title: impl fmt::Display) -> Self {
        self.title = Some(title.to_string());
        self
    }
}

impl From<DeploymentState> for Pill {
    fn from(state: DeploymentState) -> Self {
        Tone::from(state).pill(StateLabel(state))
    }
}

/// A deployment state in the UI's words: `live`, `live · warnings`, `skipped`, `health
/// checking`. The store's `Display` is the variant name, which suits logs but not pills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateLabel(pub DeploymentState);

impl fmt::Display for StateLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            DeploymentState::LiveWithWarnings => f.write_str("live · warnings"),
            DeploymentState::Noop => f.write_str("skipped"),
            state => {
                for (i, c) in state.to_string().chars().enumerate() {
                    if c.is_uppercase() && i > 0 {
                        f.write_str(" ")?;
                    }
                    write!(f, "{}", c.to_lowercase())?;
                }
                Ok(())
            }
        }
    }
}

impl From<HealthStatus> for Pill {
    fn from(status: HealthStatus) -> Self {
        Tone::from(status).pill(status)
    }
}

/// The markup; the text and title are escaped here, since templates insert it unescaped.
impl fmt::Display for Pill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let long = if self.text.chars().count() > Self::LONG {
            " pill-long"
        } else {
            ""
        };
        write!(f, r#"<span class="pill pill-{}{long}""#, self.tone)?;
        if let Some(title) = &self.title {
            write!(f, r#" title="{}""#, Escaped(title))?;
        }
        f.write_str(">")?;
        if let Some(icon) = self.tone.icon() {
            write!(f, "{icon}")?;
        }
        write!(f, "{}</span>", Escaped(&self.text))
    }
}

/// Every piece of user-derived text in the markup is escaped by `Display`.
impl askama::filters::HtmlSafe for Pill {}

/// A horizontal bar for a value out of a maximum (certificate days left, a route's share of the
/// slowest requests), drawn on the server as an SVG whose geometry is attributes: the CSP allows
/// no inline styles, so the filled width cannot be a CSS value. The bar stretches to the width
/// CSS gives `.meter`; the tone colours the fill.
#[derive(Debug, Clone, PartialEq)]
pub struct Meter {
    value: f64,
    max: f64,
    tone: Tone,
    /// What the bar shows, for assistive technology (`12 of 90 days left`).
    label: String,
}

impl Meter {
    /// The viewBox width: the fill is drawn in hundredths of the track.
    const WIDTH: f64 = 100.0;
    /// The viewBox and default rendered height, in px.
    const HEIGHT: u32 = 6;

    /// A meter of `value` out of `max`, labelled for screen readers. A value outside `0..=max`
    /// draws as an empty or full bar, and so does any value when `max` is not positive.
    pub fn new(value: f64, max: f64, tone: Tone, label: impl fmt::Display) -> Self {
        Self {
            value,
            max,
            tone,
            label: label.to_string(),
        }
    }

    /// The share of the track that is filled, from 0 to 1.
    fn fraction(&self) -> f64 {
        if self.max > 0.0 && self.value.is_finite() {
            (self.value / self.max).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// The filled width in viewBox units, to one decimal.
    fn fill_width(&self) -> f64 {
        (self.fraction() * Self::WIDTH * 10.0).round() / 10.0
    }
}

impl fmt::Display for Meter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (w, h) = (Self::WIDTH, Self::HEIGHT);
        write!(
            f,
            r#"<svg class="meter meter-{tone}" role="img" aria-label="{label}" width="{w}" height="{h}" viewBox="0 0 {w} {h}" preserveAspectRatio="none"><rect class="meter-track" width="{w}" height="{h}"></rect><rect class="meter-fill" width="{fill}" height="{h}"></rect></svg>"#,
            tone = self.tone,
            label = Escaped(&self.label),
            fill = self.fill_width(),
        )
    }
}

/// The label is escaped by `Display`; everything else is numbers.
impl askama::filters::HtmlSafe for Meter {}

/// A KPI tile: a small upper-case label, a large figure and a line of detail, the figure in the
/// tone's colour when the tone is not [`Tone::Neutral`]. Tiles go in a `<dl class="kpis">`;
/// each is a `<div>` holding the label as `<dt>` and the figure and detail as `<dd>`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kpi {
    label: String,
    value: String,
    sub: String,
    tone: Tone,
    /// A tooltip saying what the figure counts.
    title: Option<String>,
}

impl Kpi {
    /// A neutral tile.
    pub fn new(label: impl fmt::Display, value: impl fmt::Display, sub: impl fmt::Display) -> Self {
        Self {
            label: label.to_string(),
            value: value.to_string(),
            sub: sub.to_string(),
            tone: Tone::Neutral,
            title: None,
        }
    }

    /// The same tile in `tone`.
    pub fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    /// The same tile with a tooltip.
    pub fn title(mut self, title: impl fmt::Display) -> Self {
        self.title = Some(title.to_string());
        self
    }
}

/// The markup; every text is escaped here, since templates insert it unescaped.
impl fmt::Display for Kpi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, r#"<div class="kpi kpi-{}""#, self.tone)?;
        if let Some(title) = &self.title {
            write!(f, r#" title="{}""#, Escaped(title))?;
        }
        write!(
            f,
            r#"><dt class="kpi-label">{}</dt><dd class="kpi-value">{}</dd><dd class="kpi-sub">{}</dd></div>"#,
            Escaped(&self.label),
            Escaped(&self.value),
            Escaped(&self.sub),
        )
    }
}

impl askama::filters::HtmlSafe for Kpi {}

/// A count with its thousands grouped by commas, as the UI writes large numbers: `595,904`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Count(pub u64);

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digits = self.0.to_string();
        for (i, digit) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                f.write_str(",")?;
            }
            write!(f, "{digit}")?;
        }
        Ok(())
    }
}

/// A span's or a trace's time as the trace views write it (the waterfall, its span details,
/// the duration scatter), finer than [`Elapsed`] since spans are short and sit side by side, as
/// the mockup writes them: `900 µs`, `17.6 ms`, `478 ms`, `1.91 s`, and from a minute as
/// everywhere else in the UI (`3 min 5 s`). The unit is picked after rounding to what it shows,
/// so 99.96 ms reads `100 ms`, never `100.0 ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanTime(pub Duration);

impl fmt::Display for SpanTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0.as_secs_f64();
        let micros = (secs * 1e6).round();
        let tenth_ms = (secs * 1e4).round();
        let ms = (secs * 1e3).round();
        let hundredth_s = (secs * 1e2).round();
        if micros < 1e3 {
            write!(f, "{micros} µs")
        } else if tenth_ms < 1e3 {
            write!(f, "{:.1} ms", tenth_ms / 10.0)
        } else if ms < 1e3 {
            write!(f, "{ms} ms")
        } else if hundredth_s < 6e3 {
            write!(f, "{:.2} s", hundredth_s / 100.0)
        } else {
            // Whole seconds, which `Elapsed` shows from a minute on (it would cut, not round).
            write!(f, "{}", Elapsed(Duration::from_secs_f64(secs.round())))
        }
    }
}

/// A request rate per minute as the UI writes it (ADR-0062 §8): one decimal below ten (`0.4`,
/// `2.6`), a whole [`Count`] from there (`412`, `1,240`), `0` for none.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerMinute(pub f64);

impl fmt::Display for PerMinute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rate = self.0;
        if !rate.is_finite() || rate <= 0.0 {
            f.write_str("0")
        } else if rate < 9.95 {
            write!(f, "{rate:.1}")
        } else {
            // A rate is far below 2^53 requests a minute, so the cast loses nothing.
            Count(rate.round() as u64).fmt(f)
        }
    }
}

/// A percentage as the resource figures write it (ADR-0066): one decimal below ten (`0.4%`,
/// `2.6%`), whole from there (`23%`, `150%`), `0%` for none. CPU is a percent of all cores for
/// the host and of one core for a container, so it can pass 100.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Percent(pub f64);

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let share = self.0;
        if !share.is_finite() || share <= 0.0 {
            f.write_str("0%")
        } else if share < 9.95 {
            write!(f, "{share:.1}%")
        } else {
            write!(f, "{share:.0}%")
        }
    }
}

/// Bytes in use out of a total, both in the total's unit as the System page writes a size
/// ([`Memory`](crate::machine::Memory): GiB with one decimal, MiB below one GiB): `11.2 / 31.2 GiB`, `120 / 512 MiB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteUsage(pub Usage);

impl ByteUsage {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * Self::MIB;
}

impl fmt::Display for ByteUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[expect(clippy::cast_precision_loss, reason = "shown with one decimal at most")]
        let (used, total) = (self.0.used as f64, self.0.total as f64);
        if total >= Self::GIB {
            write!(f, "{:.1} / {:.1} GiB", used / Self::GIB, total / Self::GIB)
        } else {
            write!(f, "{:.0} / {:.0} MiB", used / Self::MIB, total / Self::MIB)
        }
    }
}

/// A size on disk, as the System page's images and storage write one (ADR-0078 §7): GiB with one
/// decimal, MiB, KiB, then bytes (`1.6 GiB`, `181 MiB`, `12 KiB`, `512 B`). An unknown size is
/// `—` (ADR-0066), and a sum some of whose parts are unknown is a lower bound, `≥ 3.1 GiB`
/// (from an orchestrator [`ByteTotal`](crate::orchestrator::ByteTotal)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bytes {
    bytes: Option<u64>,
    /// Whether `bytes` is only a lower bound.
    at_least: bool,
}

impl Bytes {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * Self::KIB;
    const GIB: u64 = 1024 * Self::MIB;

    /// The size in bytes, when known.
    pub fn bytes(self) -> Option<u64> {
        self.bytes
    }
}

impl From<Option<u64>> for Bytes {
    fn from(bytes: Option<u64>) -> Self {
        Self {
            bytes,
            at_least: false,
        }
    }
}

impl From<u64> for Bytes {
    fn from(bytes: u64) -> Self {
        Self::from(Some(bytes))
    }
}

/// A total with unknown parts is at least its known parts; with nothing known it is unknown.
impl From<crate::orchestrator::ByteTotal> for Bytes {
    fn from(total: crate::orchestrator::ByteTotal) -> Self {
        Self {
            bytes: (total.complete || total.bytes > 0).then_some(total.bytes),
            at_least: !total.complete,
        }
    }
}

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(bytes) = self.bytes else {
            return f.write_str("—");
        };
        if self.at_least {
            f.write_str("≥ ")?;
        }
        #[expect(clippy::cast_precision_loss, reason = "shown with one decimal at most")]
        let unit = |size: u64| bytes as f64 / size as f64;
        match bytes {
            b if b >= Self::GIB => write!(f, "{:.1} GiB", unit(Self::GIB)),
            b if b >= Self::MIB => write!(f, "{:.0} MiB", unit(Self::MIB)),
            b if b >= Self::KIB => write!(f, "{:.0} KiB", unit(Self::KIB)),
            b => write!(f, "{b} B"),
        }
    }
}

/// A figure against its maximum, as a resource meter shows it (ADR-0066 §10): host CPU against
/// 100 %, memory or disk against their size, a container against its `limits`. Its [`Tone`] is
/// `Ok` below [`Load::WARN`], `Warn` from there and `Fail` from [`Load::FAIL`] of the maximum;
/// a figure without a maximum has no `Load` and is `Neutral`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Load {
    pub value: f64,
    pub max: f64,
}

impl Load {
    /// The share of the maximum from which a load is a warning.
    pub const WARN: f64 = 0.80;
    /// The share of the maximum from which a load is bad.
    pub const FAIL: f64 = 0.95;

    /// A load of `value` out of `max`.
    pub fn new(value: f64, max: f64) -> Self {
        Self { value, max }
    }

    /// The share of the maximum in use; `None` when the maximum is not positive or the value
    /// is not a number.
    pub fn share(self) -> Option<f64> {
        (self.max > 0.0 && self.value.is_finite()).then(|| self.value / self.max)
    }

    /// Its meter, in its tone, labelled `label` for screen readers.
    pub fn meter(self, label: impl fmt::Display) -> Meter {
        Meter::new(self.value, self.max, self.into(), label)
    }
}

/// Used bytes out of the total.
impl From<Usage> for Load {
    fn from(usage: Usage) -> Self {
        #[expect(clippy::cast_precision_loss, reason = "only the share matters")]
        Self::new(usage.used as f64, usage.total as f64)
    }
}

impl From<Load> for Tone {
    fn from(load: Load) -> Self {
        match load.share() {
            Some(share) if share >= Load::FAIL => Tone::Fail,
            Some(share) if share >= Load::WARN => Tone::Warn,
            Some(_) => Tone::Ok,
            None => Tone::Neutral,
        }
    }
}

/// How long something (a container, hoster, the host) has been up, in its two largest units:
/// `45s`, `12m`, `2h 04m`, `12d 6h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uptime(pub Duration);

impl Uptime {
    /// When it started, for the tooltip.
    pub fn title(&self, now: SystemTime) -> String {
        format!(
            "up since {}",
            humantime::format_rfc3339_seconds(now - self.0)
        )
    }
}

impl fmt::Display for Uptime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0.as_secs();
        let (d, h, m) = (secs / 86_400, secs / 3_600 % 24, secs / 60 % 60);
        match secs {
            0..60 => write!(f, "{secs}s"),
            60..3_600 => write!(f, "{m}m"),
            3_600..86_400 => write!(f, "{h}h {m:02}m"),
            _ => write!(f, "{d}d {h}h"),
        }
    }
}

/// Text HTML-escaped the way Askama escapes template values.
pub(super) struct Escaped<'a>(pub(super) &'a str);

impl fmt::Display for Escaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match escape(self.0, Html) {
            Ok(safe) => write!(f, "{safe}"),
            Err(never) => match never {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_shows_its_two_largest_units() {
        let up = |secs| Uptime(Duration::from_secs(secs)).to_string();
        assert_eq!(up(45), "45s");
        assert_eq!(up(12 * 60 + 5), "12m");
        assert_eq!(up(2 * 3_600 + 4 * 60), "2h 04m");
        assert_eq!(up(12 * 86_400 + 6 * 3_600 + 59), "12d 6h");
    }

    #[test]
    fn rates_keep_a_decimal_below_ten_only() {
        let rate = |r| PerMinute(r).to_string();
        assert_eq!(rate(0.0), "0");
        assert_eq!(rate(f64::NAN), "0");
        assert_eq!(rate(0.2), "0.2");
        assert_eq!(rate(9.4), "9.4");
        assert_eq!(rate(9.96), "10");
        assert_eq!(rate(411.6), "412");
        assert_eq!(rate(1_240.0), "1,240");
    }

    #[test]
    fn states_map_to_tones() {
        assert_eq!(Tone::from(DeploymentState::Live), Tone::Ok);
        assert_eq!(Tone::from(DeploymentState::LiveWithWarnings), Tone::Warn);
        assert_eq!(Tone::from(DeploymentState::Failed), Tone::Fail);
        assert_eq!(Tone::from(DeploymentState::Rejected), Tone::Fail);
        assert_eq!(Tone::from(DeploymentState::Pulling), Tone::Progress);
        assert_eq!(Tone::from(DeploymentState::Superseded), Tone::Neutral);
        assert_eq!(Tone::from(HealthStatus::Healthy), Tone::Ok);
        assert_eq!(Tone::from(HealthStatus::CrashLooping), Tone::Fail);
        assert_eq!(Tone::from(HealthStatus::Unknown), Tone::Neutral);
    }

    #[test]
    fn certificates_map_to_tones() {
        let day = Duration::from_secs(24 * 60 * 60);
        assert_eq!(CertState::from(Duration::ZERO), CertState::Expired);
        assert_eq!(CertState::from(3 * day), CertState::Expiring);
        assert_eq!(CertState::from(60 * day), CertState::Valid);
        assert_eq!(Tone::from(CertState::Pending), Tone::Progress);
        assert_eq!(Tone::from(CertState::Expiring), Tone::Warn);
        assert_eq!(Tone::from(CertState::Expired), Tone::Fail);
        assert_eq!(CertState::Valid.pill("60 d"), None);
        assert!(CertState::Expiring.is_flagged() && !CertState::Valid.is_flagged());
    }

    #[test]
    fn deployment_states_read_as_words() {
        assert_eq!(
            StateLabel(DeploymentState::LiveWithWarnings).to_string(),
            "live · warnings"
        );
        assert_eq!(
            StateLabel(DeploymentState::HealthChecking).to_string(),
            "health checking"
        );
        assert_eq!(StateLabel(DeploymentState::Noop).to_string(), "skipped");
        assert_eq!(StateLabel(DeploymentState::Live).to_string(), "live");
    }

    #[test]
    fn a_pill_renders_its_tone_icon_and_escaped_text() {
        assert_eq!(
            Pill::from(DeploymentState::Failed).to_string(),
            format!(
                r#"<span class="pill pill-fail">{}failed</span>"#,
                Icon::Failed
            )
        );
        assert_eq!(
            Tone::Warn
                .pill("<b>3 d</b>")
                .title(r#"a "quote""#)
                .to_string(),
            format!(
                r#"<span class="pill pill-warn" title="a &#34;quote&#34;">{}&#60;b&#62;3 d&#60;/b&#62;</span>"#,
                Icon::Warning
            )
        );
        assert_eq!(
            Tone::Warn
                .pill("revision 1: deploy failed: boom")
                .to_string(),
            format!(
                r#"<span class="pill pill-warn pill-long">{}revision 1: deploy failed: boom</span>"#,
                Icon::Warning
            )
        );
        assert_eq!(
            Tone::Neutral.pill("unknown").to_string(),
            r#"<span class="pill pill-neutral">unknown</span>"#
        );
    }

    #[test]
    fn a_kpi_renders_escaped_with_its_tone() {
        assert_eq!(
            Kpi::new("p95", "1.2 s", "<slowest>")
                .tone(Tone::Warn)
                .title("over 5 min")
                .to_string(),
            r#"<div class="kpi kpi-warn" title="over 5 min"><dt class="kpi-label">p95</dt><dd class="kpi-value">1.2 s</dd><dd class="kpi-sub">&#60;slowest&#62;</dd></div>"#
        );
        assert!(
            Kpi::new("a", "b", "c")
                .to_string()
                .starts_with(r#"<div class="kpi kpi-neutral">"#)
        );
    }

    #[test]
    fn counts_group_thousands() {
        for (n, text) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1,000"),
            (595_904, "595,904"),
            (12_345_678, "12,345,678"),
        ] {
            assert_eq!(Count(n).to_string(), text);
        }
    }

    #[test]
    fn a_meter_draws_its_fraction_as_attributes() {
        let meter = Meter::new(12.0, 90.0, Tone::Warn, "12 of 90 days left");
        assert_eq!(
            meter.to_string(),
            r#"<svg class="meter meter-warn" role="img" aria-label="12 of 90 days left" width="100" height="6" viewBox="0 0 100 6" preserveAspectRatio="none"><rect class="meter-track" width="100" height="6"></rect><rect class="meter-fill" width="13.3" height="6"></rect></svg>"#
        );
        assert!(!meter.to_string().contains("style="));
    }

    #[test]
    fn a_meter_clamps_to_its_track() {
        let fill = |value, max| Meter::new(value, max, Tone::Ok, "").fill_width();
        assert_eq!(fill(150.0, 100.0), 100.0);
        assert_eq!(fill(-5.0, 100.0), 0.0);
        assert_eq!(fill(5.0, 0.0), 0.0);
        assert_eq!(fill(f64::NAN, 10.0), 0.0);
        assert_eq!(fill(1.0, 3.0), 33.3);
        assert!(
            Meter::new(1.0, 2.0, Tone::Ok, "<x>")
                .to_string()
                .contains(r#"aria-label="&#60;x&#62;""#)
        );
    }

    #[test]
    fn percentages_have_a_decimal_only_below_ten() {
        for (share, text) in [
            (0.0, "0%"),
            (-1.0, "0%"),
            (f64::NAN, "0%"),
            (0.04, "0.0%"),
            (0.4, "0.4%"),
            (9.94, "9.9%"),
            (9.96, "10%"),
            (23.4, "23%"),
            (150.0, "150%"),
        ] {
            assert_eq!(Percent(share).to_string(), text, "{share}");
        }
    }

    #[test]
    fn sizes_pick_their_unit_and_dash_the_unknown() {
        use crate::orchestrator::ByteTotal;
        let size = |bytes: u64| Bytes::from(bytes).to_string();
        assert_eq!(size(512), "512 B");
        assert_eq!(size(12 * 1024), "12 KiB");
        assert_eq!(size(181 * 1024 * 1024), "181 MiB");
        assert_eq!(size(1_717_986_918), "1.6 GiB");
        assert_eq!(Bytes::from(None).to_string(), "—");
        let total = |bytes, complete| Bytes::from(ByteTotal { bytes, complete }).to_string();
        assert_eq!(total(3 * 1024 * 1024 * 1024, true), "3.0 GiB");
        assert_eq!(total(3 * 1024 * 1024 * 1024, false), "≥ 3.0 GiB");
        assert_eq!(total(0, true), "0 B");
        assert_eq!(total(0, false), "—");
    }

    #[test]
    fn byte_usage_is_written_in_the_totals_unit() {
        const MIB: u64 = 1024 * 1024;
        const GIB: u64 = 1024 * MIB;
        let usage = |used, total| ByteUsage(Usage { used, total }).to_string();
        assert_eq!(usage(11 * GIB + GIB / 5, 32 * GIB), "11.2 / 32.0 GiB");
        assert_eq!(usage(412 * MIB, 2 * GIB), "0.4 / 2.0 GiB");
        assert_eq!(usage(120 * MIB, 512 * MIB), "120 / 512 MiB");
        assert_eq!(usage(0, 0), "0 / 0 MiB");
    }

    #[test]
    fn a_load_turns_warn_at_80_and_fail_at_95_percent() {
        let tone = |value, max| Tone::from(Load::new(value, max));
        assert_eq!(tone(0.0, 100.0), Tone::Ok);
        assert_eq!(tone(79.9, 100.0), Tone::Ok);
        assert_eq!(tone(80.0, 100.0), Tone::Warn);
        assert_eq!(tone(94.9, 100.0), Tone::Warn);
        assert_eq!(tone(95.0, 100.0), Tone::Fail);
        assert_eq!(tone(300.0, 200.0), Tone::Fail);
        // No maximum: no judgement.
        assert_eq!(tone(5.0, 0.0), Tone::Neutral);
        assert_eq!(tone(f64::NAN, 100.0), Tone::Neutral);
        assert_eq!(
            Tone::from(Load::from(Usage {
                used: 19,
                total: 20
            })),
            Tone::Fail
        );
        assert_eq!(
            Load::new(40.0, 50.0).meter("cpu"),
            Meter::new(40.0, 50.0, Tone::Warn, "cpu")
        );
    }

    #[test]
    fn span_times_are_microseconds_below_a_millisecond() {
        let shown = |us: u64| SpanTime(Duration::from_micros(us)).to_string();
        assert_eq!(shown(0), "0 µs");
        assert_eq!(shown(40), "40 µs");
        assert_eq!(shown(999), "999 µs");
        assert_eq!(shown(1_800), "1.8 ms");
        assert_eq!(shown(17_600), "17.6 ms");
        assert_eq!(shown(478_600), "479 ms");
        assert_eq!(shown(1_912_400), "1.91 s");
        assert_eq!(shown(185_000_000), "3 min 5 s");
        // The unit is picked after rounding.
        let nanos = |ns: u64| SpanTime(Duration::from_nanos(ns)).to_string();
        assert_eq!(nanos(999_600), "1.0 ms");
        assert_eq!(nanos(99_960_000), "100 ms");
        assert_eq!(nanos(999_600_000), "1.00 s");
        assert_eq!(nanos(59_996_000_000), "1 min");
        assert_eq!(nanos(99_940_000), "99.9 ms");
        assert_eq!(nanos(185_600_000_000), "3 min 6 s");
    }
}
