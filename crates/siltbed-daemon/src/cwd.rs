//! Which working directories may stand for a project (§3.13).

use std::path::Path;

/// `cwd`, unless it says nothing about the project: `/`, the home directory, or a relative path.
pub fn project_cwd<'a>(cwd: Option<&'a str>, home: Option<&Path>) -> Option<&'a str> {
    cwd.filter(|cwd| {
        let path = Path::new(cwd);
        // `Path` equality ignores a trailing slash and `.` components.
        path.is_absolute() && path != Path::new("/") && Some(path) != home
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_directories_that_can_name_a_project_are_kept() {
        let home = Some(Path::new("/Users/someone"));
        for dropped in ["/", "/Users/someone", "/Users/someone/", "work/app", ""] {
            assert_eq!(project_cwd(Some(dropped), home), None, "{dropped:?}");
        }
        for kept in ["/Users/someone/app", "/Users", "/work"] {
            assert_eq!(project_cwd(Some(kept), home), Some(kept));
        }
        assert_eq!(project_cwd(None, home), None);
        assert_eq!(
            project_cwd(Some("/Users/someone"), None),
            Some("/Users/someone")
        );
    }
}
