//! Two more things held against the routers' ledger, for installs that ask for them. Both add to
//! forkrail's own costs (`own.rs`, `state/spend/own.json`), which every router counts toward the
//! install's budget, so the install's spend is what AWS will charge and not only what a router
//! could see.
//!
//! **CloudFront's own counts** (`FORKRAIL_DISTRIBUTION`, a distribution in front of the routers).
//! The routers count each request that reaches them, and the one reading the real-time log stream
//! counts the ones CloudFront answers itself (router `edge_stream.rs`); CloudFront says those log
//! lines can go missing. CloudWatch has the distribution's totals each minute at no charge:
//! requests, bytes to viewers, bytes from them. Whatever they show over the ledger's counts was
//! served and not counted, and is added at North America's prices, the lowest (part `edge`).
//! The totals aren't split by host, so it's the install's, not a project's.
//!
//! **The whole account's bill** (`FORKRAIL_BILL_ACCOUNT=1`, an install with an AWS account to
//! itself). Once a day, the month's bill so far by service and usage type (Cost Explorer, credits
//! and refunds left out), each line put in a class, and each class's sum held against what was
//! counted of that class when the day began: the ledger's meters, the builds, forkrail's own
//! costs. What a class's bill shows over that is added as a part of its own (`bill_<class>`):
//! machines and their disks and addresses, the accelerator's hours, the log stream's shard, keys,
//! alarms, tax, and under `other` any service nothing here knows of, so a cost nobody thought to
//! meter still counts a day later. The bill is only as far as the day before, so what doesn't
//! move with traffic (`Class::steady`) is carried on to now at the same daily rate, and into a
//! new month until that month's first bill.
//!
//! Counted figures are at list price and the bill is after AWS's free allowances, so a class
//! counted in full shows no gap; one class's surplus never hides another's gap.

use std::collections::BTreeMap;

use forkrail_common::prices::{self, Nanos, Zone};
use serde::{Deserialize, Serialize};

use crate::check::{MeterSum, month_start};
use crate::own;

/// What a bill line is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// Function time and invocations: apps', the builders', forkrail's own.
    Functions,
    /// Data to and from visitors and between regions, the accelerator's per-GB part included.
    Transfer,
    /// CloudFront's requests, bytes and function runs, and its log lines (Kinesis's per line too).
    Edge,
    /// S3 and the builder's registry.
    Storage,
    /// The tables.
    Database,
    /// KMS: decrypts, and each key's month.
    Keys,
    /// Machines, their disks, public addresses and CPU credits.
    Machines,
    /// Global Accelerator's hours.
    Accelerator,
    /// The log stream's shard hours.
    Stream,
    /// CloudWatch: alarms, metrics, logs.
    Monitoring,
    Tax,
    /// A service none of the above is.
    Other,
}

impl Class {
    pub const ALL: [Class; 12] = [
        Class::Functions,
        Class::Transfer,
        Class::Edge,
        Class::Storage,
        Class::Database,
        Class::Keys,
        Class::Machines,
        Class::Accelerator,
        Class::Stream,
        Class::Monitoring,
        Class::Tax,
        Class::Other,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Class::Functions => "functions",
            Class::Transfer => "transfer",
            Class::Edge => "edge",
            Class::Storage => "storage",
            Class::Database => "database",
            Class::Keys => "keys",
            Class::Machines => "machines",
            Class::Accelerator => "accelerator",
            Class::Stream => "stream",
            Class::Monitoring => "monitoring",
            Class::Tax => "tax",
            Class::Other => "other",
        }
    }

    /// Whether its gap grows with the days rather than with traffic, so the bill's figure (a day
    /// old) can be carried on to now. Functions, transfer, CloudFront, storage and the tables are
    /// counted live; a gap of theirs is a correction, taken as it is.
    pub fn steady(self) -> bool {
        matches!(self, Class::Keys | Class::Machines | Class::Accelerator | Class::Stream | Class::Monitoring | Class::Tax | Class::Other)
    }
}

/// The class of a bill line, from Cost Explorer's service and usage type (`USE1-BoxUsage:t4g.small`).
pub fn class_of(service: &str, usage_type: &str) -> Class {
    let s = service.to_ascii_lowercase();
    let has = |part: &str| usage_type.contains(part);
    if s == "tax" || s.ends_with(" tax") {
        Class::Tax
    } else if s.contains("lambda") {
        Class::Functions
    } else if s.contains("cloudfront") {
        Class::Edge
    } else if s.contains("kinesis") {
        // The shard's hours are fixed; the rest is per log line.
        if has("ShardHour") { Class::Stream } else { Class::Edge }
    } else if s.contains("simple storage") || s.contains("container registry") {
        Class::Storage
    } else if s.contains("dynamodb") {
        Class::Database
    } else if s.contains("key management") {
        Class::Keys
    } else if s.contains("global accelerator") {
        if has("Bytes") || has("Premium") { Class::Transfer } else { Class::Accelerator }
    } else if s.contains("elastic compute cloud") {
        if has("Bytes") { Class::Transfer } else { Class::Machines }
    } else if s == "ec2 - other" {
        if has("Bytes") {
            Class::Transfer
        } else if has("EBS:") || has("CPUCredits") || has("ElasticIP") || has("PublicIPv4") {
            Class::Machines
        } else {
            Class::Other
        }
    } else if s.contains("virtual private cloud") {
        if has("PublicIPv4") { Class::Machines } else { Class::Other }
    } else if s.contains("cloudwatch") {
        Class::Monitoring
    } else if s.contains("data transfer") {
        Class::Transfer
    } else {
        Class::Other
    }
}

/// What was counted of each class this month: the ledger's meters, the builds control counted
/// (`builds_n`), and forkrail's own costs by part (the `bill_` parts aren't counts: left out).
pub fn counted(meters: &BTreeMap<String, MeterSum>, builds_n: Nanos, own_parts: &BTreeMap<String, Nanos>) -> BTreeMap<Class, Nanos> {
    let meter = |names: &[&str]| names.iter().map(|m| meters.get(*m).map_or(0, |s| s.cost_n)).sum::<Nanos>();
    let part = |names: &[&str]| names.iter().map(|p| own_parts.get(*p).copied().unwrap_or(0)).sum::<Nanos>();
    BTreeMap::from([
        (Class::Functions, meter(&["fn_mb_ms", "fn_x86_mb_ms", "fn_requests"]) + builds_n + part(&[own::FUNCTIONS])),
        (Class::Transfer, meter(&["egress_bytes", "ingress_bytes", "tunnel_bytes", "inter_region_bytes", "fn_egress_bytes"])),
        (Class::Edge, meter(&["edge_requests", "edge_bytes", "edge_origin_bytes", "edge_functions", "edge_log_lines"]) + part(&[own::EDGE])),
        (Class::Storage, meter(&["s3_get", "s3_put"]) + part(&[own::STORAGE, own::IMAGES])),
        (Class::Database, part(&[own::STATE_TABLE, own::DASHBOARD_TABLE])),
        (Class::Keys, meter(&["kms_decrypts"])),
    ])
}

/// One line of the bill as Cost Explorer gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub service: String,
    pub usage_type: String,
    pub quantity: f64,
    pub cost_n: Nanos,
}

/// A class's month so far: on the bill, counted, and the bill over the count.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClassSum {
    pub bill_n: Nanos,
    pub counted_n: Nanos,
    pub gap_n: Nanos,
    pub steady: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BillLine {
    pub service: String,
    pub usage_type: String,
    pub quantity: f64,
    pub cost_n: Nanos,
    pub class: String,
}

/// The bill held against the count (`state/spend/bill.json`, for the dashboard to show).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Bill {
    /// When it was read, and the month it's of (`202612`).
    pub at: u64,
    pub month: u32,
    /// The end of the days it has (unix seconds): the start of the day it was read on.
    pub through: u64,
    /// Everything on it, and what of it nothing counted.
    pub total_n: Nanos,
    pub uncounted_n: Nanos,
    pub classes: BTreeMap<String, ClassSum>,
    /// Its lines, dearest first; those that cost nothing and used nothing left out.
    pub lines: Vec<BillLine>,
}

/// The most lines kept: a bill has a few dozen to a few hundred.
const MAX_LINES: usize = 500;

/// `lines` held against `counted` as it was at `through`.
pub fn hold(lines: Vec<Line>, counted: &BTreeMap<Class, Nanos>, at: u64, month: u32, through: u64) -> Bill {
    let mut classes: BTreeMap<Class, ClassSum> = BTreeMap::new();
    let mut kept = Vec::new();
    for line in lines {
        let class = class_of(&line.service, &line.usage_type);
        classes.entry(class).or_default().bill_n += line.cost_n;
        if line.cost_n != 0 || line.quantity > 0.0 {
            kept.push(BillLine { service: line.service, usage_type: line.usage_type, quantity: line.quantity, cost_n: line.cost_n, class: class.name().to_owned() });
        }
    }
    for (class, n) in counted {
        classes.entry(*class).or_default().counted_n = *n;
    }
    for (class, sum) in &mut classes {
        sum.steady = class.steady();
        sum.gap_n = (sum.bill_n - sum.counted_n).max(0);
    }
    kept.sort_by(|a, b| b.cost_n.cmp(&a.cost_n).then_with(|| a.service.cmp(&b.service)).then_with(|| a.usage_type.cmp(&b.usage_type)));
    kept.truncate(MAX_LINES);
    Bill {
        at,
        month,
        through,
        total_n: classes.values().map(|c| c.bill_n).sum(),
        uncounted_n: classes.values().map(|c| c.gap_n).sum(),
        classes: classes.into_iter().map(|(class, sum)| (class.name().to_owned(), sum)).collect(),
        lines: kept,
    }
}

/// The bill's gaps as parts of forkrail's own costs at `now`: a steady class's carried on from
/// `through` at the rate it had until then, the rest as they are.
pub fn parts(bill: &Bill, now: u64) -> BTreeMap<String, Nanos> {
    let start = month_start(bill.month);
    let billed_s = bill.through.saturating_sub(start);
    let so_far_s = now.max(bill.through).saturating_sub(start);
    bill.classes
        .iter()
        .filter(|(_, sum)| sum.gap_n > 0)
        .map(|(class, sum)| {
            let n = if sum.steady && billed_s > 0 { (sum.gap_n as f64 * so_far_s as f64 / billed_s as f64).round() as Nanos } else { sum.gap_n };
            (format!("{}{class}", own::BILL_PREFIX), n)
        })
        .collect()
}

/// What the steady gaps come to a day, to carry into the next month until its first bill.
pub fn pace_per_day(bill: &Bill) -> Nanos {
    let days = bill.through.saturating_sub(month_start(bill.month)) as f64 / 86_400.0;
    if days < 1.0 {
        return 0;
    }
    (bill.classes.values().filter(|c| c.steady).map(|c| c.gap_n).sum::<Nanos>() as f64 / days).round() as Nanos
}

/// A month with no bill of its own yet, at the last month's pace (part `bill_pace`).
pub fn paced(pace_per_day: Nanos, month: u32, now: u64) -> Nanos {
    (pace_per_day as f64 * now.saturating_sub(month_start(month)) as f64 / 86_400.0).round() as Nanos
}

/// A distribution's month: requests, bytes sent to viewers, bytes viewers sent.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EdgeCount {
    pub requests: f64,
    pub bytes_out: f64,
    pub bytes_in: f64,
}

/// What the ledger counted through CloudFront, in the same three.
pub fn edge_counted(meters: &BTreeMap<String, MeterSum>) -> EdgeCount {
    let quantity = |m: &str| meters.get(m).map_or(0, |s| s.quantity) as f64;
    EdgeCount { requests: quantity("edge_requests"), bytes_out: quantity("edge_bytes"), bytes_in: quantity("edge_origin_bytes") }
}

/// What CloudFront's totals show over the ledger's counts, at North America's prices (a floor):
/// each missing request with its function's run, and the missing bytes each way.
pub fn edge_missing_n(aws: &EdgeCount, ledger: &EdgeCount) -> Nanos {
    let (request, gb_out, gb_in) = prices::cloudfront(Zone::NA);
    let over = |a: f64, l: f64| (a - l).max(0.0);
    let usd = over(aws.requests, ledger.requests) * (request + prices::CLOUDFRONT_FUNCTION)
        + over(aws.bytes_out, ledger.bytes_out) / prices::GB_BYTES * gb_out
        + over(aws.bytes_in, ledger.bytes_in) / prices::GB_BYTES * gb_in;
    (usd * 1e9).round() as Nanos
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEC: u32 = 202612;
    const DAY: u64 = 86_400;
    const D: Nanos = 1_000_000_000;

    fn line(service: &str, usage_type: &str, quantity: f64, usd: f64) -> Line {
        Line { service: service.into(), usage_type: usage_type.into(), quantity, cost_n: (usd * 1e9).round() as Nanos }
    }

    fn meters(of: &[(&str, Nanos, u64)]) -> BTreeMap<String, MeterSum> {
        of.iter().map(|(m, cost_n, quantity)| (m.to_string(), MeterSum { cost_n: *cost_n, quantity: *quantity })).collect()
    }

    #[test]
    fn each_line_has_its_class() {
        for (service, usage_type, class) in [
            ("AWS Lambda", "USE1-Lambda-GB-Second-ARM", Class::Functions),
            ("AWS Lambda", "USW1-Request-ARM", Class::Functions),
            ("Amazon CloudFront", "US-Requests-Tier2-HTTPS", Class::Edge),
            ("Amazon CloudFront", "Executions-CloudFrontFunctions", Class::Edge),
            ("Amazon Kinesis", "USE1-PutRequestPayloadUnits", Class::Edge),
            ("Amazon Kinesis", "USE1-Storage-ShardHour", Class::Stream),
            ("Amazon Simple Storage Service", "TimedStorage-ByteHrs", Class::Storage),
            ("Amazon EC2 Container Registry (ECR)", "USE1-TimedStorage-ByteHrs", Class::Storage),
            ("Amazon DynamoDB", "USE1-WriteRequestUnits", Class::Database),
            ("AWS Key Management Service", "us-east-1-KMS-Keys", Class::Keys),
            ("Amazon Elastic Compute Cloud - Compute", "USE1-BoxUsage:t4g.small", Class::Machines),
            ("Amazon Elastic Compute Cloud - Compute", "USE1-CPUCredits:t4g", Class::Machines),
            ("Amazon Elastic Compute Cloud - Compute", "USE1-DataTransfer-Out-Bytes", Class::Transfer),
            ("EC2 - Other", "USE1-EBS:VolumeUsage.gp3", Class::Machines),
            ("EC2 - Other", "USE1-USW1-AWS-Out-Bytes", Class::Transfer),
            ("EC2 - Other", "USE1-NatGateway-Hours", Class::Other),
            ("Amazon Virtual Private Cloud", "USE1-PublicIPv4:InUseAddress", Class::Machines),
            ("AWS Global Accelerator", "USE1-NA-EU-DT-Premium-Out-Bytes", Class::Transfer),
            ("AWS Global Accelerator", "Global-Accelerator-Hours", Class::Accelerator),
            ("AmazonCloudWatch", "CW:AlarmMonitorUsage", Class::Monitoring),
            ("AWS Data Transfer", "USE1-DataTransfer-Regional-Bytes", Class::Transfer),
            ("Tax", "", Class::Tax),
            // Nothing here meters these: they count as they come.
            ("Amazon Simple Queue Service", "USE1-Requests-Tier1", Class::Other),
            ("AWS CloudTrail", "USE1-DataEventsRecorded", Class::Other),
            ("AWS Cost Explorer", "USE1-APIRequest", Class::Other),
            ("A Service Launched Next Year", "USE1-Something", Class::Other),
        ] {
            assert_eq!(class_of(service, usage_type), class, "{service} {usage_type}");
        }
        // Every class has a name of its own.
        let names: std::collections::BTreeSet<&str> = Class::ALL.iter().map(|c| c.name()).collect();
        assert_eq!(names.len(), Class::ALL.len());
    }

    #[test]
    fn what_was_counted_is_the_meters_the_builds_and_forkrails_own() {
        let m = meters(&[("fn_mb_ms", 30, 0), ("fn_requests", 2, 0), ("egress_bytes", 50, 0), ("edge_requests", 7, 0), ("edge_log_lines", 1, 0), ("s3_get", 3, 0), ("kms_decrypts", 4, 0)]);
        let own_parts = BTreeMap::from([
            (own::FUNCTIONS.to_owned(), 10),
            (own::EDGE.to_owned(), 5),
            (own::STORAGE.to_owned(), 20),
            (own::IMAGES.to_owned(), 1),
            (own::STATE_TABLE.to_owned(), 6),
            (own::DASHBOARD_TABLE.to_owned(), 2),
            // Yesterday's gaps are no count: holding the bill against them would close every gap.
            ("bill_machines".to_owned(), 1000),
            ("bill_other".to_owned(), 1000),
        ]);
        let c = counted(&m, 100, &own_parts);
        assert_eq!(
            (c[&Class::Functions], c[&Class::Transfer], c[&Class::Edge], c[&Class::Storage], c[&Class::Database], c[&Class::Keys]),
            (30 + 2 + 100 + 10, 50, 7 + 1 + 5, 3 + 20 + 1, 6 + 2, 4)
        );
        assert!(!c.contains_key(&Class::Machines) && !c.contains_key(&Class::Other));
    }

    #[test]
    fn the_bill_over_the_count_is_the_gap_class_by_class() {
        let start = month_start(DEC);
        let lines = vec![
            line("AWS Lambda", "USE1-Lambda-GB-Second-ARM", 9000.0, 8.0),
            line("Amazon Elastic Compute Cloud - Compute", "USE1-BoxUsage:t4g.small", 240.0, 4.03),
            line("EC2 - Other", "USE1-EBS:VolumeUsage.gp3", 10.0, 0.80),
            line("Amazon CloudFront", "US-Requests-Tier2-HTTPS", 4_000_000.0, 4.0),
            line("Amazon Simple Queue Service", "USE1-Requests-Tier1", 900_000.0, 0.0),
            line("AWS CloudTrail", "USE1-DataEventsRecorded", 20_000.0, 0.02),
            line("Tax", "", 0.0, 2.50),
            line("AWS Budgets", "USE1-ActionEnabledBudget", 0.0, 0.0),
        ];
        // Functions counted at list price, over the bill's (the free allowance took some off);
        // CloudFront counted a dollar short; machines, tax and the trail not at all.
        let counted = BTreeMap::from([(Class::Functions, 12 * D), (Class::Edge, 3 * D), (Class::Transfer, D)]);
        let bill = hold(lines, &counted, start + 10 * DAY + 43_200, DEC, start + 10 * DAY);
        let c = |name: &str| bill.classes[name].clone();
        assert_eq!(c("functions"), ClassSum { bill_n: 8 * D, counted_n: 12 * D, gap_n: 0, steady: false });
        assert_eq!(c("edge"), ClassSum { bill_n: 4 * D, counted_n: 3 * D, gap_n: D, steady: false });
        assert_eq!(c("machines"), ClassSum { bill_n: 4_830_000_000, counted_n: 0, gap_n: 4_830_000_000, steady: true });
        assert_eq!((c("tax").gap_n, c("other").gap_n), (2_500_000_000, 20_000_000));
        // Counted and not on the bill: no gap, and its surplus closes nobody else's.
        assert_eq!(c("transfer"), ClassSum { bill_n: 0, counted_n: D, gap_n: 0, steady: false });
        assert_eq!(bill.uncounted_n, D + 4_830_000_000 + 2_500_000_000 + 20_000_000);
        assert_eq!(bill.total_n, 19_350_000_000);
        // The lines dearest first; one that's free but used stays (the queue's), one that's nothing goes.
        assert_eq!(bill.lines[0].usage_type, "USE1-Lambda-GB-Second-ARM");
        assert!(bill.lines.iter().any(|l| l.service == "Amazon Simple Queue Service" && l.class == "other"));
        assert!(!bill.lines.iter().any(|l| l.service == "AWS Budgets"));

        // Ten days billed, read at noon on the eleventh: a steady gap is carried on to now.
        let now = start + 10 * DAY + 43_200;
        let p = parts(&bill, now);
        assert_eq!(p["bill_machines"], (4_830_000_000f64 * 10.5 / 10.0).round() as Nanos);
        assert_eq!(p["bill_tax"], 2_625_000_000);
        assert_eq!(p["bill_other"], 21_000_000);
        // CloudFront's is a correction of a live count: as it is. No gap, no part.
        assert_eq!(p["bill_edge"], D);
        assert!(!p.contains_key("bill_functions") && !p.contains_key("bill_transfer"));
        // A day later with no newer bill, the steady ones have grown and the rest not.
        let later = parts(&bill, now + DAY);
        assert_eq!((later["bill_machines"], later["bill_edge"]), ((4_830_000_000f64 * 11.5 / 10.0).round() as Nanos, D));
        // What the steady ones come to a day, for the month after.
        assert_eq!(pace_per_day(&bill), (4_830_000_000 + 2_500_000_000 + 20_000_000) / 10);
        assert_eq!(paced(735_000_000, 202701, month_start(202701) + 2 * DAY), 1_470_000_000);
    }

    #[test]
    fn a_bill_of_no_whole_day_is_carried_nowhere() {
        let start = month_start(DEC);
        let bill = hold(vec![line("Tax", "", 0.0, 1.0)], &BTreeMap::new(), start + 100, DEC, start);
        assert_eq!(parts(&bill, start + DAY)["bill_tax"], D);
        assert_eq!(pace_per_day(&bill), 0);
        assert!(parts(&Bill::default(), start).is_empty());
    }

    #[test]
    fn what_cloudfront_served_over_the_count_is_added_at_the_lowest_price() {
        let ledger = edge_counted(&meters(&[("edge_requests", 0, 9_000_000), ("edge_bytes", 0, 40 * 1_073_741_824), ("edge_origin_bytes", 0, 5 * 1_073_741_824)]));
        assert_eq!(ledger, EdgeCount { requests: 9e6, bytes_out: 40.0 * prices::GB_BYTES, bytes_in: 5.0 * prices::GB_BYTES });
        // A million requests and 10 GB to viewers more than counted; fewer bytes from them (the
        // ledger's allowance for headers runs over): $1.00 + $0.10 + $0.85.
        let aws = EdgeCount { requests: 10e6, bytes_out: 50.0 * prices::GB_BYTES, bytes_in: 1.0 * prices::GB_BYTES };
        assert_eq!(edge_missing_n(&aws, &ledger), 1_950_000_000);
        // Nothing over: nothing added, however far the count is ahead.
        let ahead = EdgeCount { requests: 11e6, bytes_out: 60.0 * prices::GB_BYTES, bytes_in: 6.0 * prices::GB_BYTES };
        assert_eq!(edge_missing_n(&aws, &ahead), 0);
        // Each direction on its own: bytes from viewers over the count, alone, are 4 GB at $0.02.
        assert_eq!(edge_missing_n(&ledger, &aws), 80_000_000);
        assert_eq!(edge_missing_n(&EdgeCount::default(), &EdgeCount::default()), 0);
    }
}
