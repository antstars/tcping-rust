use chrono::{DateTime, Local};
use clap::Parser;
use std::io::IsTerminal;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// 为什么：显式指定 name = "tcping"，覆盖 Cargo.toml 中的包名，使终端执行 -V 时输出的版本信息更纯粹。
#[derive(Parser, Debug)]
#[command(name = "tcping", author, version, about = "A lightweight TCP ping tool", long_about = None)]
struct PingConfig {
    host: String,
    port: u16,
    #[arg(short, long, default_value_t = 4)]
    count: u32,
    #[arg(short = 't', long, help = "Ping continuously until stopped (Ctrl+C)")]
    continuous: bool,
    #[arg(short = 'w', long, default_value_t = 2000)]
    timeout_ms: u64,
}

#[derive(Default)]
struct SessionStatistics {
    transmitted: u32,
    successful: u32,
    unsuccessful: u32,

    start_time: Option<DateTime<Local>>,
    end_time: Option<DateTime<Local>>,
    last_successful_time: Option<DateTime<Local>>,
    last_unsuccessful_time: Option<DateTime<Local>>,

    current_uptime_start: Option<DateTime<Local>>,
    current_uptime_instant: Option<Instant>,
    longest_uptime_start: Option<DateTime<Local>>,
    longest_uptime_end: Option<DateTime<Local>>,
    longest_uptime_duration: Duration,

    total_uptime: Duration,
    session_start_instant: Option<Instant>,
    // Monotonic elapsed time; platform clocks may exclude time spent suspended.
    session_duration: Duration,

    rtt_min: Option<f64>,
    rtt_max: Option<f64>,
    rtt_sum: f64,
}

impl SessionStatistics {
    fn record_start(&mut self) {
        self.start_time = Some(Local::now());
        self.session_start_instant = Some(Instant::now());
    }

    fn record_end(&mut self) {
        self.end_time = Some(Local::now());
        let now = Instant::now();
        self.session_duration = self
            .session_start_instant
            .map_or(Duration::ZERO, |start| now.duration_since(start));
        self.finalize_uptime_period(Local::now(), now);
    }

    fn record_success(&mut self, rtt_ms: f64, timestamp: DateTime<Local>, instant: Instant) {
        self.transmitted += 1;
        self.successful += 1;
        self.last_successful_time = Some(timestamp);

        self.rtt_min = Some(self.rtt_min.map_or(rtt_ms, |min| min.min(rtt_ms)));
        self.rtt_max = Some(self.rtt_max.map_or(rtt_ms, |max| max.max(rtt_ms)));
        self.rtt_sum += rtt_ms;

        if self.current_uptime_start.is_none() {
            self.current_uptime_start = Some(timestamp);
            self.current_uptime_instant = Some(instant);
        }
    }

    // 为什么：独立处理失败逻辑，避免与成功逻辑耦合，确保连通性状态流转清晰，符合单一职责原则。
    fn record_failure(&mut self, timestamp: DateTime<Local>, instant: Instant) {
        self.transmitted += 1;
        self.unsuccessful += 1;
        self.last_unsuccessful_time = Some(timestamp);
        self.finalize_uptime_period(timestamp, instant);
    }

    fn finalize_uptime_period(&mut self, end_time: DateTime<Local>, end_instant: Instant) {
        if let Some(start) = self.current_uptime_start {
            let duration = self
                .current_uptime_instant
                .take()
                .map_or(Duration::ZERO, |start| end_instant.duration_since(start));
            self.total_uptime += duration;

            if duration > self.longest_uptime_duration {
                self.longest_uptime_duration = duration;
                self.longest_uptime_start = Some(start);
                self.longest_uptime_end = Some(end_time);
            }
            self.current_uptime_start = None;
        }
    }
}

fn main() {
    let config = PingConfig::parse();
    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();

    // 为什么：接管生命周期控制权，保证即使遇到强制中断信号（如 Ctrl+C），也能优雅跳出循环并输出完整的统计报告。
    ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })
    .expect("Error setting Ctrl-C handler");

    execute_tcp_ping(&config, running);
}

fn execute_tcp_ping(config: &PingConfig, running: Arc<AtomicBool>) {
    let target_addrs = match resolve_targets(&config.host, config.port) {
        Ok(addr) => addr,
        Err(error) => {
            eprintln!("Failed to resolve {}:{}: {error}", config.host, config.port);
            return;
        }
    };
    if target_addrs.is_empty() {
        eprintln!(
            "Failed to resolve: {}:{} (no addresses found)",
            config.host, config.port
        );
        return;
    }

    println!("TCPing {} on port {}", config.host, config.port);

    let mut stats = SessionStatistics::default();
    stats.record_start();

    let timeout = Duration::from_millis(config.timeout_ms);
    let interval = Duration::from_secs(1);
    let mut sequence = 1;

    while running.load(Ordering::SeqCst) && (config.continuous || sequence <= config.count) {
        let loop_start = Instant::now();
        let probe_instant = loop_start;
        let probe_timestamp = Local::now();

        let (tx, rx) = std::sync::mpsc::channel();
        let targets = target_addrs.clone();
        let t = timeout;

        // 为什么：将底层的阻塞式系统调用交给独立线程执行，同时在子线程内完成精确计时，防止主线程的高频轮询机制干扰 RTT 的精度计算。
        std::thread::spawn(move || {
            let _ = tx.send(connect_targets(&targets, t));
        });

        let mut latency_res = None;

        // 为什么：主线程保持极度轻量，仅负责 10 毫秒级的高频状态轮询，实现对 Ctrl+C 的毫秒级响应，彻底消除等待底层的卡顿感。
        loop {
            if !running.load(Ordering::SeqCst) {
                break;
            }
            match rx.try_recv() {
                Ok(res) => {
                    latency_res = Some(res);
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    break;
                }
            }
        }

        if !running.load(Ordering::SeqCst) {
            break;
        }

        match latency_res {
            Some(Ok((target_addr, latency_ms))) => {
                stats.record_success(latency_ms, probe_timestamp, probe_instant);
                print_status(
                    true,
                    &format!(
                        "Reply from {} ({}) on port {} TCP_conn={} time={:.3} ms",
                        config.host,
                        target_addr.ip(),
                        config.port,
                        sequence,
                        latency_ms
                    ),
                );
            }
            _ => {
                stats.record_failure(probe_timestamp, probe_instant);
                print_status(
                    false,
                    &format!(
                        "No response from {} ({}) on port {} TCP_conn={}",
                        config.host,
                        target_addrs
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", "),
                        config.port,
                        sequence
                    ),
                );
            }
        }

        sequence += 1;

        let elapsed = loop_start.elapsed();
        if elapsed < interval {
            let sleep_duration = interval - elapsed;
            let poll_interval = Duration::from_millis(50);
            let mut time_waited = Duration::ZERO;

            while time_waited < sleep_duration && running.load(Ordering::SeqCst) {
                let current_sleep = poll_interval.min(sleep_duration - time_waited);
                std::thread::sleep(current_sleep);
                time_waited += current_sleep;
            }
        }
    }

    stats.record_end();
    print_statistics(config, &stats);
}

fn print_status(success: bool, message: &str) {
    let color_enabled = std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").map_or(true, |term| term != "dumb");
    if color_enabled {
        let color = if success { "\x1b[32m" } else { "\x1b[31m" };
        println!("{color}{message}\x1b[0m");
    } else {
        println!("{message}");
    }
}

fn resolve_targets(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    (host, port)
        .to_socket_addrs()
        .map(|addresses| addresses.collect())
}

fn connect_targets(
    targets: &[SocketAddr],
    timeout: Duration,
) -> std::io::Result<(SocketAddr, f64)> {
    let mut last_error = None;
    for target in targets {
        let attempt_start = Instant::now();
        match TcpStream::connect_timeout(target, timeout) {
            Ok(stream) => {
                drop(stream);
                return Ok((*target, attempt_start.elapsed().as_secs_f64() * 1000.0));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "No addresses to connect")
    }))
}

fn print_statistics(config: &PingConfig, stats: &SessionStatistics) {
    let loss_rate = if stats.transmitted > 0 {
        (stats.unsuccessful as f64 / stats.transmitted as f64) * 100.0
    } else {
        0.0
    };

    let start = stats.start_time.unwrap();
    let end = stats.end_time.unwrap();

    let total_downtime = stats.session_duration.saturating_sub(stats.total_uptime);

    let format_time = |t: Option<DateTime<Local>>| {
        t.map_or("Never".to_string(), |t| {
            t.format("%Y-%m-%d %H:%M:%S").to_string()
        })
    };
    let format_time_failed = |t: Option<DateTime<Local>>| {
        t.map_or("Never failed".to_string(), |t| {
            t.format("%Y-%m-%d %H:%M:%S").to_string()
        })
    };

    println!("\n--- {} TCPing statistics ---", config.host);
    println!(
        "{} probes transmitted on port {} | {} received, {:.2}% packet loss",
        stats.transmitted, config.port, stats.successful, loss_rate
    );
    println!("successful probes:   {}", stats.successful);
    println!("unsuccessful probes: {}", stats.unsuccessful);
    println!(
        "last successful probe:   {}",
        format_time(stats.last_successful_time)
    );
    println!(
        "last unsuccessful probe: {}",
        format_time_failed(stats.last_unsuccessful_time)
    );

    // 为什么：将毫秒转换为 f64 进行 round (四舍五入)，防止 2.9 秒被直接向下截断显示为 2 秒，保证报表时间轴符合人类直观感受。
    let uptime_secs = (stats.total_uptime.as_millis() as f64 / 1000.0).round() as u64;
    let downtime_secs = (total_downtime.as_millis() as f64 / 1000.0).round() as u64;

    println!("total uptime:   {} seconds", uptime_secs);
    println!(
        "total downtime: {} second{}",
        downtime_secs,
        if downtime_secs != 1 { "s" } else { "" }
    );

    if let (Some(up_start), Some(up_end)) = (stats.longest_uptime_start, stats.longest_uptime_end) {
        let longest_uptime_secs =
            (stats.longest_uptime_duration.as_millis() as f64 / 1000.0).round() as u64;
        println!(
            "longest consecutive uptime:   {} seconds from {} to {}",
            longest_uptime_secs,
            up_start.format("%Y-%m-%d %H:%M:%S"),
            up_end.format("%Y-%m-%d %H:%M:%S")
        );
    } else {
        println!("longest consecutive uptime:   0 seconds");
    }

    if stats.successful > 0 {
        let avg = stats.rtt_sum / stats.successful as f64;
        println!(
            "rtt min/avg/max: {:.3}/{:.3}/{:.3} ms",
            stats.rtt_min.unwrap_or(0.0),
            avg,
            stats.rtt_max.unwrap_or(0.0)
        );
    }

    println!("--------------------------------------");
    println!("TCPing started at: {}", start.format("%Y-%m-%d %H:%M:%S"));
    println!("TCPing ended at:   {}", end.format("%Y-%m-%d %H:%M:%S"));

    let total_duration_secs = stats.session_duration.as_secs_f64().round() as i64;
    let hours = total_duration_secs / 3600;
    let minutes = (total_duration_secs % 3600) / 60;
    let seconds = total_duration_secs % 60;
    println!(
        "duration (HH:MM:SS): {:02}:{:02}:{:02}",
        hours, minutes, seconds
    );
}

#[cfg(test)]
mod tests {
    use super::{connect_targets, resolve_targets, SessionStatistics};
    use chrono::Local;
    use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener};
    use std::time::{Duration, Instant};

    #[test]
    fn resolves_ipv6_literal_with_port() {
        let targets = resolve_targets("::1", 443).unwrap();
        assert!(targets.contains(&SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443)));
    }

    #[test]
    fn resolves_numeric_ipv4_without_dns() {
        let targets = resolve_targets("127.0.0.1", 80).unwrap();
        assert!(!targets.is_empty());
        assert_eq!(targets, vec!["127.0.0.1:80".parse().unwrap()]);
    }

    #[test]
    fn tries_next_address_after_connection_failure() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let open_addr = listener.local_addr().unwrap();

        let (connected_addr, rtt) =
            connect_targets(&[closed_addr, open_addr], Duration::from_millis(500)).unwrap();

        assert_eq!(connected_addr, open_addr);
        assert!(rtt >= 0.0);
    }

    #[test]
    fn uptime_uses_monotonic_time_and_closes_on_failure() {
        let mut stats = SessionStatistics::default();
        let start = Instant::now();
        stats.record_success(1.0, Local::now(), start);
        stats.record_failure(Local::now(), start + Duration::from_secs(3));

        assert_eq!(stats.total_uptime, Duration::from_secs(3));
        assert_eq!(stats.longest_uptime_duration, Duration::from_secs(3));
        assert!(stats.current_uptime_start.is_none());
    }

    #[test]
    fn session_duration_uses_monotonic_time() {
        let mut stats = SessionStatistics::default();
        stats.record_start();
        std::thread::sleep(Duration::from_millis(30));
        stats.record_end();

        assert!(stats.session_duration >= Duration::from_millis(20));
    }
}
