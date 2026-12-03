//! Normalizes quota figures from the fields exposed by CLIProxyAPI's quota page.
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
pub(crate) struct Window {
    pub label: String,
    pub used: Option<f64>,
    pub reset: Option<DateTime<Utc>>,
    group: Option<usize>,
    pub group_name: Option<String>,
    scoped: bool,
}

impl Window {
    fn new(label: impl Into<String>, used: f64, reset: Option<DateTime<Utc>>) -> Self {
        Self {
            label: label.into(),
            used: Some(used),
            reset,
            group: None,
            group_name: None,
            scoped: false,
        }
    }

    fn exhausted(&self, now: DateTime<Utc>) -> bool {
        self.used == Some(100.0) && self.reset.is_none_or(|reset| reset > now)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Usage {
    pub plan: Option<String>,
    pub windows: Vec<Window>,
    pub extras: Vec<String>,
    pub observed: Option<DateTime<Utc>>,
    pub subscription_until: Option<DateTime<Utc>>,
    reached: bool,
}

impl Usage {
    pub fn exhausted(&self, now: DateTime<Utc>) -> bool {
        self.out_until(now).is_some()
    }

    // None means there is room. An exhausted account may have no known reset.
    pub fn out_until(&self, now: DateTime<Utc>) -> Option<Option<DateTime<Utc>>> {
        let account_windows = self
            .windows
            .iter()
            .filter(|w| w.group.is_none() && !w.scoped);
        let full = account_windows.clone().filter(|w| w.exhausted(now));
        let future_reset = |w: &Window| w.reset.filter(|reset| *reset > now);
        if full.clone().next().is_some() {
            return Some(full.filter_map(future_reset).max());
        }
        if self.reached {
            return Some(self.windows.iter().filter_map(future_reset).max());
        }
        let mut groups = BTreeSet::new();
        let mut limited = BTreeMap::<usize, Option<DateTime<Utc>>>::new();
        for window in &self.windows {
            if let Some(group) = window.group {
                groups.insert(group);
                if window.exhausted(now) {
                    let until = limited.entry(group).or_default();
                    *until = (*until).max(future_reset(window));
                }
            }
        }
        (!groups.is_empty() && groups.len() == limited.len())
            .then(|| limited.into_values().flatten().min())
    }

    pub fn scoped_limits(&self, now: DateTime<Utc>) -> BTreeSet<&str> {
        self.windows.iter().filter(|window| window.exhausted(now)).filter_map(|window| {
            window.group_name.as_deref().or_else(|| window.scoped.then_some(window.label.as_str()))
        }).collect()
    }

    pub fn fullness(&self, now: DateTime<Utc>) -> Vec<f64> {
        let mut fullest = BTreeMap::<Option<usize>, f64>::new();
        for window in self.windows.iter().filter(|w| !w.scoped) {
            if let Some(used) = window.used {
                let used = if window.reset.is_some_and(|reset| reset <= now) {
                    0.0
                } else {
                    used
                };
                let prior = fullest.entry(window.group).or_default();
                *prior = prior.max(used);
            }
        }
        let mut figures: Vec<_> = fullest.into_values().collect();
        figures.sort_by(f64::total_cmp);
        if figures.is_empty() {
            figures.push(f64::INFINITY);
        }
        figures
    }

    pub fn present(&self) -> bool {
        !self.windows.is_empty()
    }
}

fn first<'a>(value: &'a Value, names: &[&str]) -> &'a Value {
    names
        .iter()
        .find_map(|name| value.get(name).filter(|v| !v.is_null()))
        .unwrap_or(&Value::Null)
}

fn rows<'a>(value: &'a Value, name: &str, limit: usize) -> impl Iterator<Item = &'a Value> {
    value[name]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row.is_object())
        .take(limit)
}

fn number(value: &Value) -> Option<f64> {
    let number = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    number.is_finite().then_some(number)
}

fn amount(value: &Value) -> Option<f64> {
    number(value).filter(|value| (0.0..=1e12).contains(value))
}

fn percent(value: &Value) -> Option<f64> {
    number(value)
        .filter(|value| *value >= 0.0)
        .map(|value| value.min(100.0))
}

fn fraction(value: &Value) -> Option<f64> {
    let ratio = if let Some(string) = value
        .as_str()
        .and_then(|value| value.trim().strip_suffix('%'))
    {
        string.trim().parse::<f64>().ok()? / 100.0
    } else {
        number(value)?
    };
    ratio.is_finite().then(|| ratio.clamp(0.0, 1.0))
}

pub(crate) fn iso(value: &Value) -> Option<DateTime<Utc>> {
    Some(
        DateTime::parse_from_rfc3339(value.as_str()?.trim())
            .ok()?
            .to_utc(),
    )
}

fn unix(value: &Value) -> Option<DateTime<Utc>> {
    let seconds = number(value).filter(|number| *number > 0.0)?;
    let seconds = if seconds >= 1e11 {
        seconds / 1000.0
    } else {
        seconds
    };
    DateTime::from_timestamp(seconds as i64, 0)
}

fn instant(value: &Value) -> Option<DateTime<Utc>> {
    iso(value).or_else(|| unix(value))
}

fn later(now: DateTime<Utc>, value: &Value) -> Option<DateTime<Utc>> {
    let seconds = number(value).filter(|seconds| *seconds >= 0.0)?;
    now.checked_add_signed(TimeDelta::try_seconds(seconds as i64)?)
}

fn label(value: &Value, max: usize) -> Option<String> {
    let label = value.as_str()?.trim();
    if label.is_empty()
        || label.len() > max
        || !label.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'(' | b')')
        })
        || label.split_whitespace().any(|word| {
            word.len() > 24 || word.bytes().all(|b| b.is_ascii_hexdigit()) && word.len() >= 12
        })
    {
        return None;
    }
    Some(label.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn plan(value: &Value) -> Option<String> {
    let label = label(value, 40)?;
    let plan = label
        .split([' ', '_', '-'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase();
    (plan.len() <= 32
        && !plan.is_empty()
        && plan.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some(plan)
}

fn duration_label(minutes: u64) -> String {
    match minutes {
        300 => "5h".into(),
        10_080 => "wk".into(),
        40_320..=44_640 => "mo".into(),
        n if n > 0 && n % 1440 == 0 => format!("{}d", n / 1440),
        n if n > 0 && n % 60 == 0 => format!("{}h", n / 60),
        n => format!("{}m", n.max(1)),
    }
}

pub(crate) fn recorded(provider: &str, row: &Value) -> Usage {
    let quota = &row["quota"];
    let seen = iso(&quota["observed_at"]);
    let mut usage = Usage {
        observed: seen,
        subscription_until: (provider == "codex")
            .then(|| instant(&row["id_token"]["chatgpt_subscription_active_until"]))
            .flatten(),
        ..Usage::default()
    };
    let Some(values) = quota["signals"].as_object() else {
        return usage;
    };
    let signals: BTreeMap<_, _> = values
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect();
    let value = |name: &str| *signals.get(name).unwrap_or(&&Value::Null);
    match provider {
        "devin" => {
            usage.plan = plan(value("plan"));
            for (name, label) in [("daily", "day"), ("weekly", "wk")] {
                let remaining = value(&format!("{name}_quota_remaining_percent"));
                let reset = iso(value(&format!("{name}_quota_reset_at")));
                let left = if remaining
                    .as_str()
                    .is_some_and(|text| text.trim().ends_with('%'))
                {
                    fraction(remaining).map(|value| value * 100.0)
                } else {
                    number(remaining).filter(|n| (0.0..=100.0).contains(n))
                };
                if let Some(left) = left.filter(|n| *n > 0.0 || reset.is_some()) {
                    usage.windows.push(Window::new(label, 100.0 - left, reset));
                }
            }
        }
        "claude" => {
            for (name, label) in [("5h", "5h"), ("7d", "wk")] {
                if let Some(used) = percent(value(&format!(
                    "anthropic-ratelimit-unified-{name}-utilization"
                ))) {
                    let reset = unix(value(&format!("anthropic-ratelimit-unified-{name}-reset")));
                    usage
                        .windows
                        .push(Window::new(label, (used * 100.0).min(100.0), reset));
                }
            }
        }
        "codex" => {
            for (name, default) in [("primary", "5h"), ("secondary", "wk")] {
                let key = |name_field| value(&format!("x-codex-{name}-{name_field}"));
                let Some(used) = percent(key("used-percent")) else {
                    continue;
                };
                let label = match key("window-minutes") {
                    Value::Null => default.into(),
                    value => {
                        let Some(minutes) = number(value).filter(|n| *n > 0.0) else {
                            continue;
                        };
                        duration_label(minutes as u64)
                    }
                };
                let reset =
                    unix(key("reset-at")).or_else(|| later(seen?, key("reset-after-seconds")));
                usage.windows.push(Window::new(label, used, reset));
            }
        }
        _ => {}
    }
    usage
}

pub(super) fn devin(body: &Value) -> Usage {
    let status = &body["userStatus"]["planStatus"];
    let mut usage = Usage {
        plan: plan(&status["planInfo"]["planName"]),
        ..Usage::default()
    };
    for (name, label) in [("daily", "day"), ("weekly", "wk")] {
        if let Some(left) = number(&status[format!("{name}QuotaRemainingPercent")])
            .filter(|n| (0.0..=100.0).contains(n))
        {
            usage.windows.push(Window::new(
                label,
                100.0 - left,
                unix(&status[format!("{name}QuotaResetAtUnix")]),
            ));
        }
    }
    usage
}

pub(super) fn claude(body: &Value) -> Usage {
    let mut usage = Usage::default();
    let mut scoped = BTreeMap::new();
    for item in rows(body, "limits", 32).filter(|item| item["kind"] == "weekly_scoped") {
        let Some(used) = percent(&item["percent"]) else {
            continue;
        };
        let Some(model) = label(&item["scope"]["model"]["display_name"], 32) else {
            continue;
        };
        let model = model.to_ascii_lowercase().trim_end_matches(" 5").to_owned();
        let active = item["is_active"] == true;
        if !scoped.contains_key(&model)
            || active && !scoped.get(&model).is_some_and(|(active, _)| *active)
        {
            let mut window = Window::new(&model, used, iso(&item["resets_at"]));
            window.scoped = true;
            scoped.insert(model, (active, window));
        }
    }
    let credit_fields = ["limit_dollars", "used_dollars", "remaining_dollars"];
    for (key, name) in [
        ("five_hour", "5h"),
        ("seven_day", "wk"),
        ("seven_day_oauth_apps", "apps"),
        ("seven_day_opus", "opus"),
        ("seven_day_sonnet", "sonnet"),
        ("seven_day_cowork", "cowork"),
        ("iguana_necktie", "fable"),
    ] {
        let row = &body[key];
        if !scoped.contains_key(name)
            && credit_fields.iter().all(|key| row[key].is_null())
            && let Some(used) = percent(&row["utilization"])
        {
            let mut window = Window::new(name, used, iso(&row["resets_at"]));
            window.scoped = !matches!(name, "5h" | "wk");
            usage.windows.push(window);
        }
    }
    usage
        .windows
        .extend(scoped.into_values().map(|(_, window)| window));
    let extra = &body["extra_usage"];
    if extra["is_enabled"] == true {
        let mut line = if extra["spend_limit_reached"] == true {
            "extra limit reached".into()
        } else if let Some(used) = percent(&extra["utilization"]) {
            format!("extra {}%", used.floor() as u8)
        } else {
            "extra on".into()
        };
        let currency = extra["currency"]
            .as_str()
            .unwrap_or("USD")
            .trim()
            .to_ascii_uppercase();
        if currency.len() == 3
            && currency.bytes().all(|ch| ch.is_ascii_uppercase())
            && let (Some(spent), Some(cap)) = (
                amount(&extra["used_credits"]),
                amount(&extra["monthly_limit"]).filter(|n| *n > 0.0),
            )
        {
            line.push_str(&format!(
                " ({}/{})",
                money(spent, &currency),
                money(cap, &currency)
            ));
        }
        usage.extras.push(line);
    }
    if let Some(fields) = body.as_object() {
        usage.extras.extend(
            fields
                .iter()
                .filter_map(|(name, value)| {
                    if name.len() > 40
                        || !name
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                        || matches!(name.as_str(), "five_hour" | "seven_day" | "extra_usage")
                        || !credit_fields
                            .iter()
                            .chain(["utilization", "resets_at"].iter())
                            .all(|key| value.get(key).is_some())
                    {
                        return None;
                    }
                    Some(format!(
                        "{} ${:.2} left",
                        name.replace('_', " "),
                        amount(&value["remaining_dollars"])?
                    ))
                })
                .take(6),
        );
    }
    usage
}

fn flag(value: &Value) -> Option<bool> {
    value
        .as_bool()
        .or_else(
            || match value.as_str()?.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "1" | "yes" | "y" => Some(true),
                "off" | "false" | "0" | "no" | "n" => Some(false),
                _ => None,
            },
        )
        .or_else(|| value.as_f64().map(|number| number != 0.0))
}

pub(super) fn claude_tier(body: &Value) -> Option<String> {
    let org = &body["organization"];
    let field = |name| {
        org[name]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    };
    let tier = field("rate_limit_tier");
    let max = flag(&body["account"]["has_claude_max"]);
    let pro = flag(&body["account"]["has_claude_pro"]);
    let name = if field("organization_type") == "claude_team"
        && field("subscription_status") == "active"
    {
        "team"
    } else if tier.ends_with("claude_max_20x") {
        "max20"
    } else if tier.ends_with("claude_max_5x") {
        "max5"
    } else if max == Some(true) {
        "max"
    } else if pro == Some(true) {
        "pro"
    } else if (max, pro) == (Some(false), Some(false)) {
        "free"
    } else {
        return None;
    };
    Some(name.into())
}

pub(super) fn antigravity_tier(body: &Value) -> Option<String> {
    let id = ["/paidTier/id", "/currentTier/id"]
        .into_iter()
        .filter_map(|key| body.pointer(key)?.as_str())
        .find(|id| !id.trim().is_empty())?;
    Some(
        match id.trim() {
            "free-tier" => "free",
            "g1-pro-tier" => "pro",
            "g1-ultra-tier" => "ultra",
            "g1-ultra-lite-tier" => "ultra-lite",
            _ => return None,
        }
        .into(),
    )
}

fn codex_windows(body: &Value, now: DateTime<Utc>, scope: Option<&str>) -> (Vec<Window>, bool) {
    let reached =
        first(body, &["limit_reached", "limitReached"]) == true || body["allowed"] == false;
    let mut labels = BTreeSet::new();
    let windows = [
        (["primary_window", "primaryWindow"], "5h"),
        (["secondary_window", "secondaryWindow"], "wk"),
    ]
    .into_iter()
    .filter_map(|(names, fallback)| {
        let limit = first(body, &names);
        let label = match number(first(
            limit,
            &["limit_window_seconds", "limitWindowSeconds"],
        )) {
            Some(n) if n <= 0.0 => return None,
            Some(n) => duration_label((n / 60.0) as u64),
            None => fallback.into(),
        };
        let reset = unix(first(limit, &["reset_at", "resetAt"])).or_else(|| {
            later(
                now,
                first(limit, &["reset_after_seconds", "resetAfterSeconds"]),
            )
        });
        let used = percent(first(limit, &["used_percent", "usedPercent"]))
            .or_else(|| (reached && reset.is_some()).then_some(100.0))?;
        if !labels.insert(label.clone()) {
            return None;
        }
        let mut window = Window::new(
            scope.map_or_else(|| label.clone(), |scope| format!("{scope} {label}")),
            used,
            reset,
        );
        window.scoped = scope.is_some();
        Some(window)
    })
    .collect();
    (windows, reached)
}

pub(super) fn codex(body: &Value, now: DateTime<Utc>) -> Usage {
    let (windows, reached) = codex_windows(first(body, &["rate_limit", "rateLimit"]), now, None);
    let mut usage = Usage {
        plan: plan(first(body, &["plan_type", "planType"])),
        windows,
        reached,
        ..Usage::default()
    };
    let limits = first(body, &["additional_rate_limits", "additionalRateLimits"]);
    let mut additional = 0;
    for (index, entry) in limits.as_array().into_iter().flatten().enumerate() {
        if additional == 4 {
            break;
        }
        let name = label(first(entry, &["limit_name", "limitName"]), 24)
            .or_else(|| label(first(entry, &["metered_feature", "meteredFeature"]), 24))
            .map(|name| name.to_ascii_lowercase())
            .unwrap_or_else(|| format!("limit {}", index + 1));
        let (windows, _) =
            codex_windows(first(entry, &["rate_limit", "rateLimit"]), now, Some(&name));
        let prior_count = usage.windows.len();
        for window in windows {
            if !usage
                .windows
                .iter()
                .any(|prior| prior.label == window.label)
            {
                usage.windows.push(window);
            }
        }
        additional += usize::from(usage.windows.len() > prior_count);
    }
    let credits = &body["credits"];
    if credits["unlimited"] == true {
        usage.extras.push("credits unlimited".into());
    } else if let Some(balance) = amount(&credits["balance"]).filter(|n| *n > 0.0) {
        usage.extras.push(
            format!("credits {balance:.2}")
                .trim_end_matches(".00")
                .into(),
        );
    }
    let resets = first(body, &["rate_limit_reset_credits", "rateLimitResetCredits"]);
    if let Some(count) = number(first(resets, &["available_count", "availableCount"]))
        .filter(|n| (1.0..=999.0).contains(n) && n.fract() == 0.0)
    {
        usage.extras.push(format!(
            "{count:.0} reset{} banked",
            if count == 1.0 { "" } else { "s" }
        ));
    }
    usage
}

fn money(minor: f64, currency: &str) -> String {
    if currency == "USD" {
        format!("${:.2}", minor / 100.0)
    } else {
        format!("{:.2} {currency}", minor / 100.0)
    }
}

pub(super) fn xai(weekly: &Value, monthly: &Value) -> Usage {
    let credit = &weekly["config"];
    let period = first(credit, &["currentPeriod", "current_period"]);
    let kind = period["type"].as_str().unwrap_or_default();
    let period_end = instant(&period["end"]);
    let window_name = if kind.to_ascii_lowercase().contains("monthly") {
        "mo"
    } else {
        "wk"
    };
    let mut usage = Usage::default();
    let end =
        period_end.or_else(|| instant(first(credit, &["billingPeriodEnd", "billing_period_end"])));
    if let Some(used) = percent(first(
        credit,
        &["creditUsagePercent", "credit_usage_percent"],
    )) {
        usage.windows.push(Window::new(window_name, used, end));
    } else if !kind.is_empty() && period_end.is_some() {
        let mut window = Window::new(window_name, 0.0, period_end);
        window.used = None;
        usage.windows.push(window);
    }
    let configs = [credit, &monthly["config"]];
    let cents = |keys: &[&str]| {
        configs.iter().find_map(|config| {
            let value = first(config, keys);
            amount(value.get("val").unwrap_or(value))
        })
    };
    if !usage
        .windows
        .iter()
        .any(|window| window.label == "mo" && window.used.is_some())
        && let (Some(limit), Some(spent)) = (
            cents(&["monthlyLimit", "monthly_limit"]).filter(|n| *n > 0.0),
            cents(&["used"]),
        )
    {
        usage.windows.retain(|window| window.label != "mo");
        let reset = configs
            .iter()
            .find_map(|config| instant(first(config, &["billingPeriodEnd", "billing_period_end"])));
        usage
            .windows
            .push(Window::new("mo", spent.min(limit) / limit * 100.0, reset));
    }
    for config in configs {
        let products: Vec<_> = first(config, &["productUsage", "product_usage"])
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                Some(format!(
                    "{} {}%",
                    label(&row["product"], 16)?.to_ascii_lowercase(),
                    percent(first(row, &["usagePercent", "usage_percent"]))?.floor() as u8
                ))
            })
            .take(6)
            .collect();
        if !products.is_empty() {
            usage.extras.push(products.join(", "));
            break;
        }
    }
    if let Some(cap) = cents(&["onDemandCap", "on_demand_cap"]) {
        usage.extras.push(if cap == 0.0 {
            "payg off".into()
        } else if let Some(spent) = cents(&["onDemandUsed", "on_demand_used"]) {
            format!("payg {}/{}", money(spent, "USD"), money(cap, "USD"))
        } else {
            format!("payg cap {}", money(cap, "USD"))
        });
    }
    if let Some(balance) = cents(&["prepaidBalance", "prepaid_balance"]).filter(|n| *n > 0.0) {
        usage
            .extras
            .push(format!("prepaid {}", money(balance, "USD")));
    }
    usage
}

pub(super) fn grouped(body: &Value, per_model: bool) -> Usage {
    let mut windows = Vec::new();
    for (index, group) in rows(body, "groups", 20).enumerate() {
        let name = label(first(group, &["displayName", "display_name"]), 32)
            .unwrap_or_else(|| format!("Group {}", index + 1));
        let mut grouped: Vec<_> = rows(group, "buckets", 12)
            .filter_map(|bucket| {
                let left = fraction(first(bucket, &["remainingFraction", "remaining_fraction"]))?;
                let kind = bucket["window"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let (rank, meter) = match kind.as_str() {
                    "5h" | "five-hour" | "five_hour" => (0, "5h".into()),
                    "weekly" | "week" | "wk" => (1, "wk".into()),
                    _ => (
                        2,
                        label(
                            first(
                                bucket,
                                &["displayName", "display_name", "window", "description"],
                            ),
                            24,
                        )
                        .unwrap_or_else(|| "quota".into()),
                    ),
                };
                let reset = instant(first(bucket, &["resetTime", "reset_time"]));
                let mut window =
                    Window::new(format!("{name} {meter}"), 100.0 - left * 100.0, reset);
                window.group = per_model.then_some(index);
                window.group_name = per_model.then(|| name.clone());
                Some((rank, window))
            })
            .collect();
        grouped.sort_by_key(|(rank, _)| *rank);
        windows.extend(grouped.into_iter().map(|(_, window)| window));
    }
    let subscription = &body["subscription"];
    Usage {
        plan: plan(first(
            subscription,
            &["tierName", "tier_name", "plan", "tierId", "tier_id"],
        )),
        windows,
        ..Usage::default()
    }
}

fn kimi_reset(row: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    ["reset_at", "resetAt", "reset_time", "resetTime"]
        .iter()
        .find_map(|key| instant(&row[key]))
        .or_else(|| later(now, first(row, &["reset_in", "resetIn", "ttl"])))
}

fn kimi_row(row: &Value, name: String, now: DateTime<Utc>) -> Option<Window> {
    let limit = number(&row["limit"]).filter(|n| *n > 0.0)?;
    let used = number(&row["used"]).or_else(|| Some(limit - number(&row["remaining"])?))?;
    let name = label(first(row, &["name", "title"]), 24).unwrap_or(name);
    Some(Window::new(
        name,
        (used / limit * 100.0).clamp(0.0, 100.0),
        kimi_reset(row, now),
    ))
}

fn kimi_duration(window: &Value, row: &Value, detail: &Value) -> Option<String> {
    let duration = [window, row, detail]
        .into_iter()
        .find_map(|item| number(&item["duration"]))?
        .floor();
    if duration <= 0.0 {
        return None;
    }
    let unit = [window, row, detail]
        .into_iter()
        .filter_map(|item| item["timeUnit"].as_str())
        .map(str::trim)
        .find(|unit| !unit.is_empty())
        .unwrap_or_default()
        .to_ascii_uppercase();
    let unit = unit.strip_prefix("TIME_UNIT_").unwrap_or(&unit);
    let duration = duration as u64;
    let minutes = match unit.trim_end_matches('S') {
        "SECOND" if duration % 60 != 0 => return Some(format!("{duration}s")),
        "SECOND" => duration / 60,
        "HOUR" => duration.checked_mul(60)?,
        "DAY" => duration.checked_mul(1440)?,
        "WEEK" => duration.checked_mul(10080)?,
        _ => duration,
    };
    Some(duration_label(minutes))
}

pub(super) fn kimi(body: &Value, now: DateTime<Utc>) -> Usage {
    let mut usage = Usage::default();
    for (index, row) in rows(body, "limits", 20).enumerate() {
        let detail = row
            .get("detail")
            .filter(|value| value.is_object())
            .unwrap_or(row);
        let name = label(first(row, &["name", "title", "scope"]), 24)
            .or_else(|| kimi_duration(&row["window"], row, detail))
            .unwrap_or_else(|| format!("limit {}", index + 1));
        usage.windows.extend(kimi_row(detail, name, now));
    }
    usage
        .windows
        .extend(kimi_row(&body["usage"], "wk".into(), now));
    let month = &body["usages"]["limit_month_total"];
    if let Some(ratio) = number(&month["used_ratio"]) {
        usage.windows.push(Window::new(
            "mo",
            ratio.clamp(0.0, 1.0) * 100.0,
            kimi_reset(month, now),
        ));
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kimi_windows_default_to_minutes_and_preserve_non_whole_minutes() {
        let now = Utc::now();
        let usage = kimi(
            &json!({
                "limits":[
                    {"window":{"duration":120},"detail":{"limit":100,"used":80}},
                    {"window":{"duration":30,"timeUnit":"TIME_UNIT_SECOND"},"detail":{"limit":20,"remaining":12}},
                    {"window":{"duration":90,"timeUnit":"seconds"},"detail":{"limit":20,"remaining":12}},
                    {"window":{"duration":60,"timeUnit":"unknown"},"detail":{"limit":5,"used":4}}
                ],
                "usage":{"limit":100,"used":63},
                "usages":{"limit_month_total":{"used_ratio":0.34}}
            }),
            now,
        );
        let labels: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.label.as_str())
            .collect();
        assert_eq!(labels, ["2h", "30s", "90s", "1h", "wk", "mo"]);
    }

    #[test]
    fn codex_counts_four_distinct_usable_limits_and_requires_meter_data() {
        let now = Utc::now();
        let limits = |name| {
            json!({
                "limitName":name,
                "rateLimit":{"primaryWindow":{"usedPercent":100,"resetAfterSeconds":75}}
            })
        };
        let usage = codex(
            &json!({
                "additionalRateLimits":[
                    null, {}, limits("alpha"), limits("alpha"), limits("beta"), limits("gamma"),
                    limits("delta"), limits("epsilon")
                ]
            }),
            now,
        );
        let names: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.label.as_str())
            .collect();
        assert_eq!(names, ["alpha 5h", "beta 5h", "gamma 5h", "delta 5h"]);
        assert_eq!(usage.windows[0].reset, Some(now + TimeDelta::seconds(75)));
        assert!(!usage.exhausted(now));
        let no_meter = codex(
            &json!({"rate_limit":{"allowed":false},"plan_type":"pro"}),
            now,
        );
        assert!(!no_meter.present());
    }
}
