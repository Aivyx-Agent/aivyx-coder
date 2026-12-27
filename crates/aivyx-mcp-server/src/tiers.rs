//! `AccessLevel` and the three tier→tool-name mappings. Each tier's set is
//! additive over the previous (`plan` ⊂ `edit` ⊂ `execute`), verified
//! against real `Tool::mutates_outside_session()` classifications and
//! `delegate_task`'s own exclusion precedent — see the plan's Global
//! Constraints for the full accounting of why each tool landed where it
//! did.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessLevel {
    Plan,
    Edit,
    Execute,
}

impl AccessLevel {
    /// Every level, lowest first. `docs/stable/config.txt` lists these as
    /// `[mcp_server] max_access_level`'s accepted values.
    pub const ALL: [AccessLevel; 3] = [Self::Plan, Self::Edit, Self::Execute];

    /// The spelling `parse` accepts.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Edit => "edit",
            Self::Execute => "execute",
        }
    }

    /// Parses the MCP tool parameter / config value. Case-sensitive,
    /// exactly "plan" | "edit" | "execute" — no aliases, so a typo fails
    /// loudly rather than silently mapping to something unintended.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "plan" => Ok(Self::Plan),
            "edit" => Ok(Self::Edit),
            "execute" => Ok(Self::Execute),
            other => Err(format!(
                "invalid access_level {other:?} -- must be \"plan\", \"edit\", or \"execute\""
            )),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Plan => 0,
            Self::Edit => 1,
            Self::Execute => 2,
        }
    }

    /// `true` if `self` does not exceed `ceiling` -- used to reject a
    /// `code` call's requested level against the operator-configured max.
    pub fn at_most(&self, ceiling: &AccessLevel) -> bool {
        self.rank() <= ceiling.rank()
    }

    /// Whether a session at this level gets the tool `name`. A list of what
    /// is allowed, so a tool nobody sorted into a level is in none. Not in
    /// it either: commands, git writes and saving memory, which the gate
    /// refuses in every session because nobody is there to approve them
    /// (docs/manual/guide/13-mcp.md).
    pub fn allows(&self, name: &str) -> bool {
        const PLAN: &[&str] = &[
            "read_file", "grep", "glob", "git_read", "go_to_definition", "find_references",
            "set_tasks", "memory_read", "load_skill",
        ];
        const EDIT: &[&str] = &["write_file", "edit_file", "delete_file", "move_file", "patch_file"];
        // Reach a service outside the session (the web, a model server).
        const EXECUTE: &[&str] = &[
            "web_fetch", "web_search", "generate_svg", "generate_image", "upscale_image",
            "generate_3d",
        ];
        let lists: &[&[&str]] = match self {
            Self::Plan => &[PLAN],
            Self::Edit => &[PLAN, EDIT],
            Self::Execute => &[PLAN, EDIT, EXECUTE],
        };
        lists.iter().any(|list| list.contains(&name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lists_every_level_and_each_parses_back() {
        // No wildcard: a new level fails to compile here until it is in
        // `ALL` (and so in docs/stable/config.txt).
        for level in AccessLevel::ALL {
            match level {
                AccessLevel::Plan | AccessLevel::Edit | AccessLevel::Execute => {}
            }
            assert_eq!(AccessLevel::parse(level.as_str()), Ok(level));
        }
        let ranks: Vec<u8> = AccessLevel::ALL.iter().map(AccessLevel::rank).collect();
        assert_eq!(ranks, [0, 1, 2]);
    }

    #[test]
    fn parse_accepts_exactly_the_three_valid_strings() {
        assert_eq!(AccessLevel::parse("plan"), Ok(AccessLevel::Plan));
        assert_eq!(AccessLevel::parse("edit"), Ok(AccessLevel::Edit));
        assert_eq!(AccessLevel::parse("execute"), Ok(AccessLevel::Execute));
    }

    #[test]
    fn parse_rejects_anything_else() {
        assert!(AccessLevel::parse("Plan").is_err(), "case-sensitive");
        assert!(AccessLevel::parse("danger-full-access").is_err());
        assert!(AccessLevel::parse("").is_err());
    }

    #[test]
    fn at_most_orders_plan_below_edit_below_execute() {
        assert!(AccessLevel::Plan.at_most(&AccessLevel::Plan));
        assert!(AccessLevel::Plan.at_most(&AccessLevel::Execute));
        assert!(!AccessLevel::Execute.at_most(&AccessLevel::Plan));
        assert!(!AccessLevel::Edit.at_most(&AccessLevel::Plan));
        assert!(AccessLevel::Execute.at_most(&AccessLevel::Execute));
    }

    #[test]
    fn each_level_adds_to_the_one_below() {
        let allowed = |name: &str| AccessLevel::ALL.map(|level| level.allows(name));
        assert_eq!(allowed("read_file"), [true, true, true]);
        assert_eq!(allowed("write_file"), [false, true, true]);
        assert_eq!(allowed("web_fetch"), [false, false, true]);
        assert_eq!(allowed("generate_image"), [false, false, true]);
        assert_eq!(allowed("run_shell"), [false, false, false], "refused by the gate anyway");
        assert_eq!(allowed("a_tool_added_later"), [false, false, false]);
    }
}
