use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

fn output(program: &str, args: &[&str]) -> Result<String, String> {
    let result = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !result.status.success() {
        return Err(format!("{program} exited with {}", result.status));
    }
    String::from_utf8(result.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|e| e.to_string())
}

pub(super) fn sample(path: &Path) -> String {
    let cpu = output("/usr/sbin/sysctl", &["-n", "hw.logicalcpu"]);
    let load = output("/usr/sbin/sysctl", &["-n", "vm.loadavg"]);
    let memory = output("/usr/sbin/sysctl", &["-n", "hw.memsize"])
        .and_then(|s| s.parse::<u64>().map_err(|e| e.to_string()));
    let processes = output("/bin/ps", &["-axo", "pid=,ppid=,rss="])
        .map(|text| process_memory(&text, std::process::id()));
    let mut lines = vec![format!(
        "CPU: {} logical cores · load {}",
        cpu.unwrap_or_else(|e| e),
        load.unwrap_or_else(|e| e)
    )];
    lines.push(match memory {
        Ok(bytes) => format!("RAM: 전체 {}", gib(bytes)),
        Err(error) => format!("RAM: 조회 실패 · {error}"),
    });
    lines.push(match processes {
        Ok((runtime, children)) => format!(
            "Rust remote + MCP RSS: {} MiB · Codex 및 자식 프로세스 RSS 합계: {} MiB",
            runtime / 1024,
            children / 1024,
        ),
        Err(error) => format!("Process RAM: 조회 실패 · {error}"),
    });
    let disk = Command::new("/bin/df").arg("-k").arg(path).output();
    lines.push(match disk {
        Ok(result) if result.status.success() => {
            let text = String::from_utf8_lossy(&result.stdout);
            let fields = text
                .lines()
                .nth(1)
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>();
            match (
                fields.get(1).and_then(|s| s.parse::<u64>().ok()),
                fields.get(3).and_then(|s| s.parse::<u64>().ok()),
            ) {
                (Some(total), Some(available)) => format!(
                    "Disk: 전체 {} · 사용 가능 {}",
                    gib(total.saturating_mul(1024)),
                    gib(available.saturating_mul(1024))
                ),
                _ => "Disk: 조회 실패 · df output unavailable".into(),
            }
        }
        _ => "Disk: 조회 실패".into(),
    });
    lines.join("\n")
}

fn process_memory(text: &str, root: u32) -> (u64, u64) {
    let rows: Vec<(u32, u32, u64)> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
            ))
        })
        .collect();
    let mut owned = HashSet::from([root]);
    loop {
        let before = owned.len();
        for (pid, parent, _) in &rows {
            if owned.contains(parent) {
                owned.insert(*pid);
            }
        }
        if owned.len() == before {
            break;
        }
    }
    let own = rows
        .iter()
        .find(|(pid, _, _)| *pid == root)
        .map_or(0, |(_, _, rss)| *rss);
    let children = rows
        .iter()
        .filter(|(pid, _, _)| *pid != root && owned.contains(pid))
        .map(|(_, _, rss)| rss)
        .sum();
    (own, children)
}

fn gib(bytes: u64) -> String {
    let hundredths = u128::from(bytes) * 100 / (1_u128 << 30);
    format!("{}.{:02} GiB", hundredths / 100, hundredths % 100)
}

#[cfg(test)]
mod tests {
    #[test]
    fn process_totals_include_descendants_without_unrelated_processes() {
        assert_eq!(
            super::process_memory("30 20 300\n10 1 100\n20 10 200\n40 1 9000", 10),
            (100, 500)
        );
    }
}
