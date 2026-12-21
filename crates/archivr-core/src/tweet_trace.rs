use anyhow::{Result, bail};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
};

pub const DEFAULT_MAX_POSTS: usize = 300;
pub const DEFAULT_MAX_REQUESTS: usize = 600;

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct TraceNode {
    pub id: String,
    pub author_id: String,
    pub reply_to: Option<String>,
    pub quoted_id: Option<String>,
    #[serde(default)]
    pub retweeted_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceLimits {
    pub max_posts: usize,
    pub max_author_hops: Option<usize>,
    pub max_requests: usize,
}

impl Default for TraceLimits {
    fn default() -> Self {
        Self {
            max_posts: DEFAULT_MAX_POSTS,
            max_author_hops: None,
            max_requests: DEFAULT_MAX_REQUESTS,
        }
    }
}

impl TraceLimits {
    pub fn from_env() -> Self {
        let max_posts = env::var("ARCHIVR_TWEET_TRACE_MAX_POSTS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MAX_POSTS);
        let max_author_hops = env::var("ARCHIVR_TWEET_TRACE_MAX_HOPS").ok().and_then(|v| {
            let t = v.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<usize>().ok()
            }
        });
        let max_requests = env::var("ARCHIVR_TWEET_TRACE_MAX_REQUESTS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MAX_REQUESTS);
        Self {
            max_posts,
            max_author_hops,
            max_requests,
        }
    }
}

pub trait TraceSource {
    fn fetch_node(&mut self, id: &str) -> Result<Option<TraceNode>>;
    fn fetch_replies(&mut self, id: &str, author_id: &str) -> Result<Vec<String>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceGraph {
    pub seed_id: String,
    pub nodes: Vec<TraceNode>,
    pub authors: Vec<String>,
    pub truncated: bool,
    pub missing: Vec<String>,
}

enum FetchOutcome {
    Found(TraceNode),
    Missing,
    BudgetExhausted,
}

fn fetch_cached_node(
    id: &str,
    source: &mut dyn TraceSource,
    fetched: &mut HashMap<String, Option<TraceNode>>,
    requests: &mut usize,
    limits: TraceLimits,
) -> Result<FetchOutcome> {
    if let Some(cached) = fetched.get(id) {
        return Ok(match cached {
            Some(node) => FetchOutcome::Found(node.clone()),
            None => FetchOutcome::Missing,
        });
    }
    if *requests >= limits.max_requests {
        return Ok(FetchOutcome::BudgetExhausted);
    }
    *requests += 1;
    let node = source.fetch_node(id)?;
    fetched.insert(id.to_string(), node.clone());
    Ok(match node {
        Some(node) => FetchOutcome::Found(node),
        None => FetchOutcome::Missing,
    })
}

pub fn expand(
    seed_id: &str,
    source: &mut dyn TraceSource,
    limits: TraceLimits,
) -> Result<TraceGraph> {
    if limits.max_posts == 0 || limits.max_requests == 0 {
        bail!("trace limits must allow at least 1 post and 1 request");
    }

    let mut requests = 0usize;
    let mut fetched: HashMap<String, Option<TraceNode>> = HashMap::new();
    let seed_node = match fetch_cached_node(seed_id, source, &mut fetched, &mut requests, limits)? {
        FetchOutcome::Found(node) => node,
        FetchOutcome::Missing | FetchOutcome::BudgetExhausted => {
            bail!("target tweet {seed_id} is unavailable or deleted");
        }
    };

    let mut included: HashMap<String, TraceNode> = HashMap::new();
    let mut node_hops: HashMap<String, usize> = HashMap::new();
    let mut missing: Vec<String> = Vec::new();
    let mut missing_set: HashSet<String> = HashSet::new();
    let mut truncated = false;

    included.insert(seed_node.id.clone(), seed_node.clone());
    node_hops.insert(seed_node.id.clone(), 0);

    let mut current_hop = 0usize;
    let mut queue: VecDeque<String> = VecDeque::from([seed_node.id]);
    let mut deferred_links: VecDeque<(TraceNode, usize)> = VecDeque::new();

    loop {
        while let Some(id) = queue.pop_front() {
            let Some(node) = included.get(&id).cloned() else {
                continue;
            };
            let hop = node_hops[&id];

            // 1) Upward reply parent: the whole reply lineage, regardless of author.
            if let Some(parent_id) = node.reply_to.as_deref().filter(|s| !s.is_empty())
                && !included.contains_key(parent_id)
                && !missing_set.contains(parent_id)
            {
                if included.len() >= limits.max_posts {
                    truncated = true;
                    break;
                }
                match fetch_cached_node(parent_id, source, &mut fetched, &mut requests, limits)? {
                    FetchOutcome::Found(parent) => {
                        let pid = parent.id.clone();
                        included.insert(pid.clone(), parent);
                        node_hops.insert(pid.clone(), hop);
                        queue.push_back(pid);
                    }
                    FetchOutcome::Missing => {
                        if missing_set.insert(parent_id.to_string()) {
                            missing.push(parent_id.to_string());
                        }
                    }
                    FetchOutcome::BudgetExhausted => {
                        truncated = true;
                        break;
                    }
                }
            }

            // 2) Downward self-replies written by the same author.
            if !node.author_id.is_empty() {
                if requests >= limits.max_requests {
                    truncated = true;
                    break;
                }
                requests += 1;
                let reply_ids = source.fetch_replies(&node.id, &node.author_id)?;
                for reply_id in reply_ids {
                    if included.contains_key(&reply_id) || missing_set.contains(&reply_id) {
                        continue;
                    }
                    if included.len() >= limits.max_posts {
                        truncated = true;
                        break;
                    }
                    match fetch_cached_node(&reply_id, source, &mut fetched, &mut requests, limits)?
                    {
                        FetchOutcome::Found(child) => {
                            if child.author_id == node.author_id {
                                let cid = child.id.clone();
                                included.insert(cid.clone(), child);
                                node_hops.insert(cid.clone(), hop);
                                queue.push_back(cid);
                            }
                        }
                        FetchOutcome::Missing => {
                            if missing_set.insert(reply_id.clone()) {
                                missing.push(reply_id);
                            }
                        }
                        FetchOutcome::BudgetExhausted => {
                            truncated = true;
                            break;
                        }
                    }
                }
                if truncated {
                    break;
                }
            }

            // 3) Quoted and retweeted posts: same-author links expand at the
            // current hop; cross-author links start a new author component at
            // hop + 1.
            for linked_id in [node.quoted_id.as_deref(), node.retweeted_id.as_deref()] {
                let Some(linked_id) = linked_id.filter(|s| !s.is_empty()) else {
                    continue;
                };
                if included.contains_key(linked_id) || missing_set.contains(linked_id) {
                    continue;
                }
                if included.len() >= limits.max_posts {
                    truncated = true;
                    break;
                }
                match fetch_cached_node(linked_id, source, &mut fetched, &mut requests, limits)? {
                    FetchOutcome::Found(qnode) => {
                        if qnode.author_id == node.author_id {
                            if included.len() >= limits.max_posts {
                                truncated = true;
                                break;
                            }
                            let qid = qnode.id.clone();
                            included.insert(qid.clone(), qnode);
                            node_hops.insert(qid.clone(), hop);
                            queue.push_back(qid);
                        } else if limits.max_author_hops.is_none_or(|max| hop < max) {
                            deferred_links.push_back((qnode, hop + 1));
                        }
                    }
                    FetchOutcome::Missing => {
                        if missing_set.insert(linked_id.to_string()) {
                            missing.push(linked_id.to_string());
                        }
                    }
                    FetchOutcome::BudgetExhausted => {
                        truncated = true;
                        break;
                    }
                }
            }
            if truncated {
                break;
            }
        }

        if truncated || deferred_links.is_empty() {
            break;
        }

        current_hop += 1;
        while let Some((qnode, qhop)) = deferred_links.pop_front() {
            debug_assert_eq!(qhop, current_hop);
            if included.contains_key(&qnode.id) {
                continue;
            }
            if included.len() >= limits.max_posts {
                truncated = true;
                break;
            }
            let qid = qnode.id.clone();
            included.insert(qid.clone(), qnode);
            node_hops.insert(qid.clone(), qhop);
            queue.push_back(qid);
        }

        if truncated {
            break;
        }
    }

    let nodes = order_trace_nodes(seed_id, &included, &node_hops);
    let mut authors = Vec::new();
    let mut seen_authors = HashSet::new();
    for node in &nodes {
        if !node.author_id.is_empty() && seen_authors.insert(node.author_id.clone()) {
            authors.push(node.author_id.clone());
        }
    }

    Ok(TraceGraph {
        seed_id: seed_id.to_string(),
        nodes,
        authors,
        truncated,
        missing,
    })
}

fn status_sort_key(id: &str) -> (u8, u128, &str) {
    match id.parse::<u128>() {
        Ok(num) => (0, num, id),
        Err(_) => (1, 0, id),
    }
}

fn order_trace_nodes(
    seed_id: &str,
    included: &HashMap<String, TraceNode>,
    node_hops: &HashMap<String, usize>,
) -> Vec<TraceNode> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut roots: Vec<String> = Vec::new();

    for node in included.values() {
        if let Some(parent_id) = node.reply_to.as_deref()
            && parent_id != node.id
            && included.contains_key(parent_id)
        {
            children
                .entry(parent_id.to_string())
                .or_default()
                .push(node.id.clone());
        } else {
            roots.push(node.id.clone());
        }
    }

    for kids in children.values_mut() {
        kids.sort_by(|a, b| status_sort_key(a).cmp(&status_sort_key(b)));
    }

    // Find the root of the seed's reply component.
    let mut seed_root = seed_id.to_string();
    let mut seen = HashSet::from([seed_root.clone()]);
    while let Some(node) = included.get(&seed_root) {
        if let Some(parent_id) = node.reply_to.as_deref()
            && included.contains_key(parent_id)
            && seen.insert(parent_id.to_string())
        {
            seed_root = parent_id.to_string();
        } else {
            break;
        }
    }

    roots.sort_by(|a, b| {
        (
            a != &seed_root,
            node_hops.get(a).copied().unwrap_or(usize::MAX),
            status_sort_key(a),
        )
            .cmp(&(
                b != &seed_root,
                node_hops.get(b).copied().unwrap_or(usize::MAX),
                status_sort_key(b),
            ))
    });

    let mut ordered = Vec::with_capacity(included.len());
    let mut visited = HashSet::with_capacity(included.len());

    fn visit(
        id: &str,
        included: &HashMap<String, TraceNode>,
        children: &HashMap<String, Vec<String>>,
        visited: &mut HashSet<String>,
        ordered: &mut Vec<TraceNode>,
    ) {
        if !visited.insert(id.to_string()) {
            return;
        }
        if let Some(node) = included.get(id) {
            ordered.push(node.clone());
        }
        if let Some(kids) = children.get(id) {
            for kid in kids {
                visit(kid, included, children, visited, ordered);
            }
        }
    }

    for root in roots {
        visit(&root, included, &children, &mut visited, &mut ordered);
    }

    if visited.len() < included.len() {
        let mut remaining: Vec<String> = included
            .keys()
            .filter(|id| !visited.contains(*id))
            .cloned()
            .collect();
        remaining.sort_by(|a, b| {
            (
                node_hops.get(a).copied().unwrap_or(usize::MAX),
                status_sort_key(a),
            )
                .cmp(&(
                    node_hops.get(b).copied().unwrap_or(usize::MAX),
                    status_sort_key(b),
                ))
        });
        for id in remaining {
            visit(&id, included, &children, &mut visited, &mut ordered);
        }
    }

    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockTraceSource {
        nodes: HashMap<String, TraceNode>,
        replies: HashMap<(String, String), Vec<String>>,
        node_calls: usize,
        reply_calls: usize,
    }

    impl MockTraceSource {
        fn new() -> Self {
            Self {
                nodes: HashMap::new(),
                replies: HashMap::new(),
                node_calls: 0,
                reply_calls: 0,
            }
        }

        fn add(&mut self, id: &str, author: &str, reply_to: Option<&str>, quoted: Option<&str>) {
            self.add_linked(id, author, reply_to, quoted, None);
        }

        fn add_linked(
            &mut self,
            id: &str,
            author: &str,
            reply_to: Option<&str>,
            quoted: Option<&str>,
            retweeted: Option<&str>,
        ) {
            self.nodes.insert(
                id.to_string(),
                TraceNode {
                    id: id.to_string(),
                    author_id: author.to_string(),
                    reply_to: reply_to.map(str::to_string),
                    quoted_id: quoted.map(str::to_string),
                    retweeted_id: retweeted.map(str::to_string),
                },
            );
            if let Some(parent) = reply_to {
                self.replies
                    .entry((parent.to_string(), author.to_string()))
                    .or_default()
                    .push(id.to_string());
            }
        }
    }

    impl TraceSource for MockTraceSource {
        fn fetch_node(&mut self, id: &str) -> Result<Option<TraceNode>> {
            self.node_calls += 1;
            Ok(self.nodes.get(id).cloned())
        }

        fn fetch_replies(&mut self, id: &str, author_id: &str) -> Result<Vec<String>> {
            self.reply_calls += 1;
            Ok(self
                .replies
                .get(&(id.to_string(), author_id.to_string()))
                .cloned()
                .unwrap_or_default())
        }
    }

    #[test]
    fn sketch_graph_expands_reply_chain_quotes_and_cross_author_parents() {
        // Mirrors the user's sketch:
        // - Column 1 (author A): 1 (root) -> 2 (reply to 1) -> 3 (target seed)
        // - Column 3 (author A): 7 (top, quotes B's 201) -> 8 (reply to 7) -> 9 (reply to 8) -> 10
        // - Cross links: 8 replies/splits to 2; 9 quotes 5 (same author A)
        // - Column 2 (author A): 4 -> 5 -> 6 (4 replies to another author's 900, included)
        // - Author B: 200 -> 201 -> 202 (entered via 7's QT to 201)
        let mut src = MockTraceSource::new();
        src.add("900", "other", None, None);
        src.add("1", "a1", None, None);
        src.add("2", "a1", Some("1"), None);
        src.add("3", "a1", Some("2"), None); // seed
        src.add("4", "a1", Some("900"), None);
        src.add("5", "a1", Some("4"), None);
        src.add("6", "a1", Some("5"), None);
        src.add("7", "a1", None, Some("201"));
        src.add("8", "a1", Some("7"), Some("2"));
        src.add("9", "a1", Some("8"), Some("5"));
        src.add("10", "a1", Some("9"), None);
        src.add("200", "a2", None, None);
        src.add("201", "a2", Some("200"), None);
        src.add("202", "a2", Some("201"), None);

        // Wait: in the sketch, 8 connects to 2 via arrow (reply or quote); here 8 quotes 2 and 9 quotes 5,
        // wait: let's also link 2 -> 8 via quote from 2 to 8 or 8 -> 2 so 8 is reachable from 2!
        // In the sketch, arrow goes from 8 -> 2 (8 replies to 2 or 2 quotes 8). Let's make 2 quote 8 so
        // upward/downward from seed 3 reaches 2 -> 8 -> 7 & 9 -> 10 & 5 -> 4 & 6!
        src.nodes.get_mut("2").unwrap().quoted_id = Some("8".to_string());

        let graph = expand("3", &mut src, TraceLimits::default()).unwrap();
        let ids: HashSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        for expected in [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "200", "201", "202", "900",
        ] {
            assert!(ids.contains(expected), "missing node {expected}");
        }
        assert_eq!(
            graph.authors,
            vec!["a1".to_string(), "other".to_string(), "a2".to_string()]
        );
        assert!(!graph.truncated);
        assert!(graph.missing.is_empty());
        // Seed component starts with root "1" before "3".
        assert_eq!(graph.nodes[0].id, "1");
    }

    #[test]
    fn includes_cross_author_reply_chain_and_expands_each_included_author() {
        // Alternating authors in one reply chain, like @ItsCraftTastic's post
        // replying to @ReallyPhant: every ancestor is included and each
        // included author's own self-replies expand too.
        let mut src = MockTraceSource::new();
        src.add("1", "phant", None, None);
        src.add("2", "craft", Some("1"), None);
        src.add("3", "phant", Some("2"), None);
        src.add("4", "craft", Some("3"), None); // seed
        src.add("5", "phant", Some("3"), None);

        let graph = expand("4", &mut src, TraceLimits::default()).unwrap();
        let ids: Vec<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["1", "2", "3", "4", "5"]);
        assert_eq!(
            graph.authors,
            vec!["phant".to_string(), "craft".to_string()]
        );
    }

    #[test]
    fn includes_cross_author_parent_of_quoted_post() {
        let mut src = MockTraceSource::new();
        src.add("1", "a", None, Some("2"));
        src.add("2", "b", Some("3"), None);
        src.add("3", "c", Some("4"), None);
        src.add("4", "d", None, None);

        let graph = expand("1", &mut src, TraceLimits::default()).unwrap();
        let ids: HashSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["1", "2", "3", "4"]));
    }

    #[test]
    fn includes_retweeted_source_and_its_links() {
        let mut src = MockTraceSource::new();
        src.add_linked("1", "a", None, None, Some("2"));
        src.add_linked("2", "b", None, Some("3"), None);
        src.add_linked("3", "c", Some("4"), None, None);
        src.add_linked("4", "d", None, None, None);

        let graph = expand("1", &mut src, TraceLimits::default()).unwrap();
        let ids: HashSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["1", "2", "3", "4"]));
    }

    #[test]
    fn handle_rename_does_not_split_same_author_id() {
        // Matching is strictly by numeric author_id regardless of handle.
        let mut src = MockTraceSource::new();
        src.add("10", "42", None, None);
        src.add("11", "42", Some("10"), None);
        let graph = expand("11", &mut src, TraceLimits::default()).unwrap();
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.authors, vec!["42"]);
    }

    #[test]
    fn missing_target_fails_but_missing_neighbors_are_recorded() {
        let mut src = MockTraceSource::new();
        assert!(expand("404", &mut src, TraceLimits::default()).is_err());

        src.add("10", "a1", Some("999"), Some("888"));
        let graph = expand("10", &mut src, TraceLimits::default()).unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.missing, vec!["999", "888"]);
        assert!(!graph.truncated);
    }

    #[test]
    fn handles_cycles_without_infinite_loops() {
        let mut src = MockTraceSource::new();
        src.add("1", "a1", Some("2"), Some("2"));
        src.add("2", "a1", Some("1"), Some("1"));
        let graph = expand("1", &mut src, TraceLimits::default()).unwrap();
        assert_eq!(graph.nodes.len(), 2);
        assert!(!graph.truncated);
    }

    #[test]
    fn truncates_cleanly_at_max_posts() {
        let mut src = MockTraceSource::new();
        src.add("1", "a1", None, None);
        src.add("2", "a1", Some("1"), None);
        src.add("3", "a1", Some("2"), None);
        src.add("4", "a1", Some("3"), None);

        let limits = TraceLimits {
            max_posts: 2,
            max_author_hops: None,
            max_requests: 100,
        };
        let graph = expand("4", &mut src, limits).unwrap();
        assert_eq!(graph.nodes.len(), 2);
        assert!(graph.truncated);
    }

    #[test]
    fn respects_max_author_hops_when_configured() {
        let mut src = MockTraceSource::new();
        src.add("1", "a1", None, Some("2"));
        src.add("2", "a2", None, Some("3"));
        src.add("3", "a3", None, None);

        let limits = TraceLimits {
            max_posts: 100,
            max_author_hops: Some(1),
            max_requests: 100,
        };
        let graph = expand("1", &mut src, limits).unwrap();
        let ids: Vec<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["1", "2"]);
        assert!(!graph.truncated);
    }
}
