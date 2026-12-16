use std::{collections::HashSet, fs, time::SystemTime};

/// 通配符 token：字面字符 / 单字符 / 任意长度 / 字符类
#[derive(Clone)]
enum GlobToken {
    Lit(char),
    Any,
    Star,
    /// 字符类，支持 `[abc]` / `[a-z]` / `[0-9]` / `[!abc]`（取反）
    Class { singles: Vec<char>, ranges: Vec<(char, char)>, negated: bool },
}

/// 把模式解析成 token 流。未闭合的 `[` 退化为字面字符，避免整条规则失效。
fn parse_glob(pat: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pat.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => { tokens.push(GlobToken::Star); i += 1; }
            '?' => { tokens.push(GlobToken::Any); i += 1; }
            '[' => {
                let start = i + 1;
                let mut j = start;
                // 取反字符若在首位，不参与 ']' 的字面判定
                if j < chars.len() && (chars[j] == '!' || chars[j] == '^') { j += 1; }
                // `]` 紧跟 `[` 或 `[!` 时按字面字符处理
                if j < chars.len() && chars[j] == ']' { j += 1; }
                while j < chars.len() && chars[j] != ']' { j += 1; }
                if j >= chars.len() {
                    tokens.push(GlobToken::Lit('['));
                    i += 1;
                    continue;
                }
                let inner = &chars[start..j];
                let (negated, body) = if inner.first().is_some_and(|c| *c == '!' || *c == '^') {
                    (true, &inner[1..])
                } else {
                    (false, inner)
                };
                let mut singles = Vec::new();
                let mut ranges = Vec::new();
                let mut k = 0;
                while k < body.len() {
                    if k + 2 < body.len() && body[k + 1] == '-' {
                        ranges.push((body[k], body[k + 2]));
                        k += 3;
                    } else {
                        singles.push(body[k]);
                        k += 1;
                    }
                }
                tokens.push(GlobToken::Class { singles, ranges, negated });
                i = j + 1;
            }
            c => { tokens.push(GlobToken::Lit(c)); i += 1; }
        }
    }
    tokens
}

fn token_matches(tok: &GlobToken, c: char) -> bool {
    match tok {
        GlobToken::Lit(x) => *x == c,
        GlobToken::Any => true,
        GlobToken::Class { singles, ranges, negated } => {
            let hit = singles.contains(&c) || ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi);
            if *negated { !hit } else { hit }
        }
        GlobToken::Star => false,
    }
}

/// glob 匹配：`*` 任意长度、`?` 单字符、`[range]` 字符类。
/// 用滚动数组 DP，O(模式长度 × 名字长度)；线程名 ≤ 15 字节、包名一般百字以内，开销可忽略。
/// 注意：空模式沿用旧语义返回 false（调用方不会传空模式）。
pub fn fnmatch(pat: &str, name: &str) -> bool {
    if pat.is_empty() { return false; }
    let tokens = parse_glob(pat);
    let name: Vec<char> = name.chars().collect();
    let n = name.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for tok in &tokens {
        let mut next = vec![false; n + 1];
        match tok {
            GlobToken::Star => {
                // star 吞零个字符时沿用 dp[j]；吞一个字符时延续 next[j-1]
                next[0] = dp[0];
                for j in 1..=n {
                    next[j] = dp[j] || next[j - 1];
                }
            }
            _ => {
                for j in 0..n {
                    if dp[j] && token_matches(tok, name[j]) {
                        next[j + 1] = true;
                    }
                }
            }
        }
        dp = next;
    }
    dp[n]
}

fn rule_prio(pat: &str) -> i32 {
    if pat.is_empty() { return 200; }
    if !pat.contains('*') && !pat.contains('?') && !pat.contains('[') { return 1000 + pat.len() as i32; }
    let nw = pat.chars().filter(|c| !matches!(c, '*' | '?' | '[' | ']')).count() as i32;
    if pat.contains('[') { 500 + nw } else if pat.contains('?') { 300 + nw } else { 100 + nw }
}

#[derive(Clone)]
pub struct Rule {
    pub pkg: String,
    pub thread: String,
    pub cpus: String,
    #[allow(dead_code)]
    pub prio: i32,
    /// 包级规则的 cpuset 子目录（load 时预生成）；线程规则为空，匹配时按合并集合创建
    pub cpuset_dir: String,
}

/// 解析单个 JSON 条目的结构化结果
pub struct ParsedEntry {
    pub packages: Vec<String>,
    pub other_cpus: String,
    /// (cpus, thread_name, prio)
    pub thread_rules: Vec<(String, String, i32)>,
}

/// 从 JSON 条目中提取 packages / other_cpus / thread_rules
pub fn parse_entry(entry: &json::JsonValue) -> Option<ParsedEntry> {
    let pl: Vec<String> = entry["packages"].members()
        .filter_map(|v| v.as_str().map(String::from)).collect();
    if pl.is_empty() { return None; }
    let other = entry["cpuset"]["other"].as_str().unwrap_or("0").to_string();
    let mut thread_rules = Vec::new();
    if entry["cpuset"]["comm"].is_object() {
        for (cpus, names) in entry["cpuset"]["comm"].entries() {
            // 空 cpus 键：{p_core} 等占位符在 2 层 SOC 上会展开成空字符串。
            // 直接丢弃会让渲染/解码线程规则整片失效（退回 other 小核再被 render_guard
            // 推拉）。回退到 other 目标，至少与包级策略保持一致。
            let eff_cpus = if cpus.trim().is_empty() {
                if other.trim().is_empty() { continue; }
                static WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    crate::warn!("config: empty cpus key in comm, fallback to other ({})", other);
                }
                other.as_str()
            } else {
                cpus
            };
            for nv in names.members() {
                if let Some(name) = nv.as_str() {
                    if name.trim().is_empty() {
                        continue;
                    }
                    thread_rules.push((eff_cpus.to_string(), name.to_string(), rule_prio(name)));
                }
            }
        }
    }
    Some(ParsedEntry { packages: pl, other_cpus: other, thread_rules })
}

#[derive(Clone)]
pub struct AppConfig {
    pub rules: Vec<Rule>,
    pub pkg_set: HashSet<String>,
    pub wild: Vec<String>,
    pub mtime: SystemTime,
    pub ebpf: bool,
    pub topo: crate::cpuset::CpuTopology,
    /// asoul 兼容豁免集合：检测到 asoul 模块时，名单内包名完全不干扰
    pub asoul_ignore: HashSet<String>,
    /// 前台感知：缓存后台进程（oom_score_adj>=900）收缩到 e_core，回前台自动恢复
    pub foreground_aware: bool,
    /// 动态负载感知：按 /proc/{tid}/stat tick 增量对包级 fallback 线程升降档
    pub load_aware: bool,
    /// 是否向 Aether Scheduler 发送前台变化信号（默认 true）
    /// 进程被迁入自建 cpuset 子组后不再出现于 top-app/cgroup.procs，
    /// Scheduler 的 inotify 监听失效，需此旁路通知其重新查询前台应用
    pub notify_scheduler: bool,
    /// 用户黑名单：features.blacklist 列出的包名完全不受控
    /// （不绑核、不纳入缓存、不注入 eBPF 白名单），优先级高于一切规则
    pub blacklist: HashSet<String>,
    /// 渲染安全护栏：渲染线程强制高性能核 + 拒绝单核绑核，防 fence 超时黑屏（默认 true）
    pub render_guard: bool,
    /// 包级绑核目标的最小核数（默认 4）。目标不足时按 p_core → hp_core 顺序并入。
    /// 核集过小会让多线程应用挤在小核上导致卡顿；设为 1 可禁用。
    /// 仅作用于包级 other，用户手写的线程规则不扩充
    pub min_cpus: usize,
    /// λmod：基于拉格朗日乘子 + perf_event 实测的绑核求解（默认 true）。
    /// 开启时取代 load_aware 的 tick 启发式
    pub lagrange_enable: bool,
    /// 未收录应用的自动分配缓存开关（features.auto-for-none，默认 true）
    pub auto_for_none: bool,
    /// 精确包名 → rules 下标列表。线程规则匹配原本对每个线程线性遍历全部规则，
    /// 千级线程 × 数百规则在首次全量 apply 时是百万次字符串比较。建索引后
    /// 每线程只看自己包名的规则，复杂度降到 O(该包规则数)。
    /// 含通配的 pkg 不进精确索引，另放 wild_rule_indices 走 fnmatch 兜底。
    pub rule_index: std::collections::HashMap<String, Vec<usize>>,
    /// 含通配符的包级/线程规则下标
    pub wild_rule_indices: Vec<usize>,
}

impl AppConfig {
    /// 重建规则索引。必须在任何 rules 增删/retain 之后调用——
    /// apply_blacklist/apply_asoul_ignore 的 retain 会使旧下标失效。
    pub fn rebuild_rule_index(&mut self) {
        let mut index: std::collections::HashMap<String, Vec<usize>> =
            std::collections::HashMap::new();
        let mut wild_idx = Vec::new();
        for (i, r) in self.rules.iter().enumerate() {
            if r.pkg.contains('*') || r.pkg.contains('?') || r.pkg.contains('[') {
                wild_idx.push(i);
            } else {
                index.entry(r.pkg.clone()).or_default().push(i);
            }
        }
        self.rule_index = index;
        self.wild_rule_indices = wild_idx;
    }

    /// 取某包名的规则下标切片，未命中返回空
    pub fn rule_indices(&self, pkg: &str) -> &[usize] {
        self.rule_index.get(pkg).map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// 包名是否命中黑名单（含 :suffix 进程按其 base_pkg 判定）
    pub fn in_blacklist(&self, pkg: &str) -> bool {
        if self.blacklist.is_empty() { return false; }
        let base = pkg.split(':').next().unwrap_or(pkg);
        self.blacklist.contains(pkg) || self.blacklist.contains(base)
    }

    /// 合并自动分配缓存并重新应用豁免过滤。
    /// 缓存条目可能重新引入黑名单包或 asoul 名单包，故每次 merge 后必须重施过滤
    pub fn merge_cache(&mut self) {
        cache::merge(&mut self.pkg_set, &mut self.rules);
        self.apply_blacklist();
        self.apply_asoul_ignore();
        self.rebuild_rule_index();
    }
}

/// 检测 asoul 模块是否安装（其守护进程以 /data/adb/asoul_affinity_opt 为根）
pub fn asoul_detected() -> bool {
    std::path::Path::new("/data/adb/asoul_affinity_opt").exists()
}

/// 读取 asoul 兼容名单（每行一个包名，# 开头为注释），仅在 asoul 模块存在时读取
pub fn asoul_gamelist() -> HashSet<String> {
    if !asoul_detected() {
        return HashSet::new();
    }
    std::fs::read_to_string("/sdcard/Android/Aether/gamelist")
        .map(|s| {
            s.lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

impl AppConfig {
    pub fn load(path: &str, topo: &crate::cpuset::CpuTopology) -> Option<Self> {
        let data = fs::read_to_string(path).ok()?;
        let root = json::parse(&data).ok()?;

        // 彩蛋
        if root["nekonemo"].as_str() == Some("meow") {
            let count = if root.is_object() { root.entries().count() } else { 0 };
            if count <= 1 {
                info!("嗷呜~💗艇长才不是猫娘喵！！！");
                return None;
            }
        }

        let ebpf = root["features"]["ebpf"].as_bool().unwrap_or(false);
        let auto_for_none = root["features"]["auto-for-none"].as_bool().unwrap_or(true);
        let foreground_aware = root["features"]["foreground"].as_bool().unwrap_or(true);
        let load_aware = root["features"]["load_aware"].as_bool().unwrap_or(true);
        let notify_scheduler = root["features"]["notify_scheduler"].as_bool().unwrap_or(true);
        // 渲染安全护栏：默认开启，防单核/小核渲染导致 fence 超时黑屏
        let render_guard = root["features"]["render_guard"].as_bool().unwrap_or(true);
        // 包级最小核数：默认 4，防止多线程应用全挤在小核上卡顿
        let min_cpus = root["features"]["min_cpus"].as_u64().unwrap_or(4).max(1) as usize;
        // λmod：默认开启，用 perf_event 实测替代 tick 启发式
        let lagrange_enable = root["features"]["lagrange"]["enable"].as_bool()
            .or_else(|| root["features"]["lagrange"].as_bool())
            .unwrap_or(true);
        // 用户黑名单：features.blacklist 数组，列入的包名完全不受控
        let blacklist: HashSet<String> = root["features"]["blacklist"].members()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let entries = if root.is_array() { &root } else { &root["rules"] };
        if !entries.is_array() { return None; }

        let mut rules = Vec::new();
        let mut pkg_set = HashSet::new();
        let mut wild = Vec::new();

        for e in entries.members() {
            let Some(pe) = parse_entry(e) else { continue };
            // 多包名规则：每个包名都要生成完整规则，此前只给 packages[0] 生成，
            // 次包名只进 pkg_set 却没有任何 Rule，线程匹配时永远落空。
            let other_set = crate::cpuset::from_range(&pe.other_cpus);
            let other_dir = other_set.to_range_string();
            let other_cpuset_dir = if topo.cpuset_enabled {
                crate::cpuset::create_cpuset_dir(
                    &format!("{}/{}", crate::common::base_cpuset(), other_dir),
                    &other_dir, &topo.mems_str,
                ).then_some(other_dir).unwrap_or_default()
            } else {
                String::new()
            };
            for pk in &pe.packages {
                pkg_set.insert(pk.clone());
                if pk.contains('*') || pk.contains('?') || pk.contains('[') { wild.push(pk.clone()); }
                rules.push(Rule {
                    pkg: pk.clone(),
                    thread: String::new(),
                    cpus: pe.other_cpus.clone(),
                    prio: 200,
                    cpuset_dir: other_cpuset_dir.clone(),
                });
                for (cpus, name, prio) in &pe.thread_rules {
                    rules.push(Rule {
                        pkg: pk.clone(),
                        thread: name.clone(),
                        cpus: cpus.clone(),
                        prio: *prio,
                        cpuset_dir: String::new(),
                    });
                }
            }
        }

        let mt = fs::metadata(path).ok()?.modified().ok()?;
        let mut cfg = AppConfig {
            rules, pkg_set, wild, mtime: mt, ebpf, topo: topo.clone(),
            asoul_ignore: HashSet::new(),
            foreground_aware, load_aware, notify_scheduler,
            blacklist, render_guard, min_cpus, lagrange_enable, auto_for_none,
            rule_index: std::collections::HashMap::new(),
            wild_rule_indices: Vec::new(),
        };
        cfg.apply_blacklist();
        cfg.apply_asoul_ignore();
        cfg.rebuild_rule_index();
        Some(cfg)
    }

    /// 该包是否存在线程级规则（含 :suffix 子进程按 base_pkg 判定）
    pub fn pkg_has_thread_rules(&self, pkg: &str) -> bool {
        let base = pkg.split(':').next().unwrap_or(pkg);
        self.rules.iter().any(|r| {
            !r.thread.is_empty() && (fnmatch(&r.pkg, pkg) || (base != pkg && fnmatch(&r.pkg, base)))
        })
    }

    /// 应用用户黑名单：从规则/包名/通配中彻底剔除，使其不被任何路径选中。
    /// 需在 cache::merge 之后再次调用（缓存条目可能重新引入黑名单包）
    pub fn apply_blacklist(&mut self) -> usize {
        if self.blacklist.is_empty() { return 0; }
        // 克隆以脱离 self 借用，供 retain 闭包使用
        let bl = self.blacklist.clone();
        let hit = |p: &String| {
            let base = p.split(':').next().unwrap_or(p);
            bl.contains(p) || bl.contains(base)
        };
        let n_before = self.rules.len();
        // 规则同样按 base_pkg 判定，避免带 :suffix 的死规则残留
        self.rules.retain(|r| !hit(&r.pkg));
        self.pkg_set.retain(|p| !hit(p));
        self.wild.retain(|w| !hit(w));
        let removed = n_before - self.rules.len();
        if removed > 0 {
            crate::info!("blacklist: {} pkgs, filtered {} rules",
                self.blacklist.len(), removed);
        }
        removed
    }

    /// 应用 asoul 豁免：过滤规则/包名/通配，返回是否发生豁免
    pub fn apply_asoul_ignore(&mut self) -> bool {
        let ignore = asoul_gamelist();
        if ignore.is_empty() { return false; }
        let n_before = self.rules.len();
        self.rules.retain(|r| !ignore.contains(&r.pkg));
        self.pkg_set.retain(|p| !ignore.contains(p));
        self.wild.retain(|w| !ignore.contains(w));
        // 仅在首次装载或确有剔除时打日志，避免 merge_cache 反复调用刷屏
        let removed = n_before - self.rules.len();
        if self.asoul_ignore.is_empty() || removed > 0 {
            crate::info!("asoul compat: ignoring {} pkgs (filtered {} rules)",
                ignore.len(), removed);
        }
        self.asoul_ignore = ignore;
        true
    }
}

pub mod cache {
    use std::{collections::HashSet, fs};
    use super::Rule;

    const FILE: &str = "/sdcard/Android/Aether/threads_cache";

    pub fn merge(set: &mut HashSet<String>, rules: &mut Vec<Rule>) {
        let data = match fs::read_to_string(FILE) { Ok(x) => x, Err(_) => return };
        let root = match json::parse(&data) { Ok(x) => x, Err(_) => return };
        if !root.is_array() { return; }
        // 配置里已有规则优先；逆序遍历让缓存文件中靠后的条目生效（最新），
        // 并按包名去重，避免 merge_cache 多次触发时重复追加规则。
        let mut existing: HashSet<String> = rules.iter().map(|r| r.pkg.clone()).collect();
        let mut seen_pkgs = HashSet::new();
        let mut added = 0usize;
        for entry in root.members().rev() {
            let Some(pe) = super::parse_entry(entry) else { continue };
            let def = pe.packages[0].clone();
            if !seen_pkgs.insert(def.clone()) { continue; }
            for pk in &pe.packages {
                if existing.contains(pk) { continue; }
                set.insert(pk.clone());
                rules.push(Rule { pkg: pk.clone(), thread: String::new(), cpus: pe.other_cpus.clone(), prio: 200, cpuset_dir: String::new() });
                for (cpus, name, prio) in &pe.thread_rules {
                    rules.push(Rule { pkg: pk.clone(), thread: name.clone(), cpus: cpus.clone(), prio: *prio, cpuset_dir: String::new() });
                }
                existing.insert(pk.clone());
                added += 1;
            }
        }
        info!("cache entries loaded: {}", added);
    }

    /// 用 JSON 库读写 cache，按包名去重覆盖（避免无限膨胀）
    /// 黑名单: 已知无需记忆的系统服务
    pub fn is_blacklisted(pkg: &str) -> bool {
        if pkg.ends_with(":widgetProvider") || pkg.ends_with(":searchDataService")
            || pkg.ends_with(":coreService") || pkg.ends_with(":cognitionService")
            || pkg.ends_with(":bert") || pkg.ends_with(":bertAlgo")
            || pkg.ends_with(":privacy") || pkg.ends_with(":kit7")
            || pkg.ends_with(":services") || pkg.ends_with(":daemon")
            || pkg == "android.process.media" || pkg == "android.process.acore"
            || pkg.starts_with("com.qualcomm.") || pkg.starts_with(".qti")
            || pkg.starts_with(".qms") || pkg.starts_with(".cacert")
            || pkg.starts_with(".dataservices")
        {
            return true;
        }
        // 系统应用前缀（各厂商系统组件，不参与自动分配）
        pkg.starts_with("com.android.") || pkg.starts_with("android.")
            || pkg.starts_with("com.google.android.") || pkg.starts_with("com.miui.")
            || pkg.starts_with("com.xiaomi.") || pkg.starts_with("com.qti.")
            || pkg.starts_with("com.qualcomm.") || pkg.starts_with("vendor.")
            || pkg.starts_with("com.oplus.") || pkg.starts_with("com.oneplus.")
            || pkg.starts_with("com.coloros.") || pkg.starts_with("com.heytap.")
            || pkg.starts_with("com.vivo.") || pkg.starts_with("com.huawei.")
            || pkg.starts_with("com.honor.") || pkg.starts_with("com.samsung.")
            || pkg.starts_with("com.sec.android.") || pkg.starts_with("com.meizu.")
            || pkg.starts_with("org.codeaurora.") || pkg.starts_with("com.miui.securitycenter")
            || pkg.starts_with("com.lbe.") || pkg.starts_with("com.miui.powerkeeper")
    }

    /// 构建单条缓存条目（线程按负载分级到 big/mid1/mid2/little）
    fn build_entry(pkg: &str, all: &[(i32, String, Vec<(i32, String)>)], big: &str, mid1: &str, mid2: &str, little: &str) -> Option<json::JsonValue> {
        let mut big_names = Vec::new();
        let mut mid1_names = Vec::new();
        let mut mid2_names = Vec::new();
        let mut lil_names = Vec::new();
        let has_mid = !mid1.is_empty() || !mid2.is_empty();
        for (_, _, th) in all.iter().filter(|(_, n, _)| n == pkg) {
            for (_, comm) in th {
                let load = est_load(comm);
                if load >= 8 { big_names.push(comm.clone()); }
                else if load >= 6 && !mid1.is_empty() { mid1_names.push(comm.clone()); }
                else if load >= 5 && has_mid { mid2_names.push(comm.clone()); }
                else { lil_names.push(comm.clone()); }

            }
        }

        let mut comm_map: std::collections::BTreeMap<&str, Vec<&str>> = std::collections::BTreeMap::new();
        for n in &big_names { comm_map.entry(big).or_default().push(n); }
        for n in &mid1_names { comm_map.entry(mid1).or_default().push(n); }
        for n in &mid2_names { comm_map.entry(mid2).or_default().push(n); }

        let mut entry = json::JsonValue::new_object();
        entry["friendly"] = json::JsonValue::String(format!("[auto] {}", pkg));
        let mut pkgs = json::JsonValue::new_array();
        let _ = pkgs.push(pkg);
        entry["packages"] = pkgs;
        let mut cs = json::JsonValue::new_object();
        cs["other"] = json::JsonValue::String(little.to_string());
        if !big_names.is_empty() || !mid1_names.is_empty() || !mid2_names.is_empty() {
            let mut cm = json::JsonValue::new_object();
            for (cpus, ns) in &comm_map {
                let mut arr = json::JsonValue::new_array();
                for n in ns { let _ = arr.push(*n); }
                cm[*cpus] = arr;
            }
            cs["comm"] = cm;
        }
        entry["cpuset"] = cs;
        Some(entry)
    }

    /// 批量保存：一次读-去重-写，避免多个新应用时循环全量读写
    pub fn save_batch(pkgs: &[String], all: &[(i32, String, Vec<(i32, String)>)], big: &str, mid1: &str, mid2: &str, little: &str,
        user_blacklist: &HashSet<String>) -> usize {
        let mut entries = Vec::new();
        for pkg in pkgs {
            if is_blacklisted(pkg) { continue; }
            // 用户黑名单二次兜底：不依赖调用方 filter，杜绝写入
            let base = pkg.split(':').next().unwrap_or(pkg);
            if user_blacklist.contains(pkg) || user_blacklist.contains(base) { continue; }
            if let Some(entry) = build_entry(pkg, all, big, mid1, mid2, little) {
                entries.push(entry);
            }
        }
        if entries.is_empty() { return 0; }
        save_batch_entries(&mut entries);
        entries.len()
    }

    fn save_batch_entries(entries: &mut Vec<json::JsonValue>) {
        let _ = fs::create_dir_all("/sdcard/Android/Aether");
        // 用 JSON 库读写，按包名去重
        let old = fs::read_to_string(FILE).unwrap_or_default();
        let arr: json::JsonValue = if old.trim().is_empty() || !old.trim_start().starts_with('[') {
            json::JsonValue::new_array()
        } else {
            json::parse(&old).unwrap_or(json::JsonValue::new_array())
        };
        let new_pkgs: std::collections::HashSet<String> = entries.iter()
            .filter_map(|e| e["packages"][0].as_str().map(String::from)).collect();
        // 去重：过滤掉与新增包同名的老条目
        let mut deduped = json::JsonValue::new_array();
        for e in arr.members() {
            let keep = match e["packages"][0].as_str() {
                Some(old_pkg) => !new_pkgs.contains(old_pkg),
                None => true,
            };
            if keep {
                let _ = deduped.push(e.clone());
            }
        }
        for e in entries.drain(..) {
            let _ = deduped.push(e);
        }
        let _ = fs::write(FILE, json::stringify_pretty(deduped, 2).as_bytes());
    }

    fn est_load(name: &str) -> i32 {
        if name.contains("Render") || name.contains("Gfx") || name.contains("GL") || name.contains("Vulkan") { return 10; }
        if name.contains("Decode") || name.contains("Codec") || name.contains("Video") || name.contains("Audio") { return 8; }
        if name.contains("Main") || name.contains("Unity") || name.contains("Game")
            || name.contains("Native") || name.contains("RHI") || name.contains("TaskGraph") { return 9; }
        if name.contains("Worker") || name.contains("Thread") || name.contains("Job") { return 5; }
        if name.contains("Io") || name.contains("Network") || name.contains("Http") { return 3; }
        if name.contains("Background") || name.contains("Idle") || name.contains("Pool") { return 1; }
        5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_exact() {
        assert!(fnmatch("UnityMain", "UnityMain"));
        assert!(!fnmatch("UnityMain", "UnityMain2"));
        assert!(!fnmatch("", "anything"));
    }

    #[test]
    fn fnmatch_star() {
        assert!(fnmatch("Render*", "RenderThread"));
        assert!(fnmatch("Render*", "Render"));
        assert!(!fnmatch("Render*", "PreRender"));
        assert!(fnmatch("com.*.game", "com.foo.game"));
        // 多个 * 曾是字面量，现在应正常工作
        assert!(fnmatch("*Thread-*", "UnityThread-123"));
        assert!(fnmatch("a*b*c", "aXXbYYc"));
        assert!(!fnmatch("a*b*c", "aXXbYY"));
    }

    #[test]
    fn fnmatch_question() {
        assert!(fnmatch("Thread-???", "Thread-123"));
        assert!(!fnmatch("Thread-???", "Thread-12"));
        assert!(!fnmatch("Thread-???", "Thread-1234"));
        // 与 * 组合
        assert!(fnmatch("Thread-??*", "Thread-12abc"));
    }

    #[test]
    fn fnmatch_class() {
        assert!(fnmatch("Thread-[0-9]", "Thread-5"));
        assert!(!fnmatch("Thread-[0-9]", "Thread-x"));
        assert!(fnmatch("GLThread[12]", "GLThread1"));
        assert!(!fnmatch("GLThread[12]", "GLThread3"));
        // 取反类
        assert!(fnmatch("Thread-[!0-9]", "Thread-x"));
        assert!(!fnmatch("Thread-[!0-9]", "Thread-5"));
        // 未闭合的 [ 退化为字面字符，不炸整条规则
        assert!(fnmatch("Thread-[abc", "Thread-[abc"));
    }

    #[test]
    fn glob_priority_order() {
        // 优先级算法承诺的排序关系必须成立
        assert!(rule_prio("UnityMain") > rule_prio("Thread-[0-9]"));
        assert!(rule_prio("Thread-[0-9]") > rule_prio("Thread-???"));
        assert!(rule_prio("Thread-???") > rule_prio("Render*"));
    }
}
