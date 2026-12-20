pub mod config;
pub mod exporter;

use crate::config::{
    Configuration, NO_BRANCH_NAME, PRERELEASE_WEIGHT_FEATURE, PRERELEASE_WEIGHT_MAIN,
    PRERELEASE_WEIGHT_RELEASE, PRERELEASE_WEIGHT_TAG,
};
use anyhow::{Result, anyhow};
use chrono::DateTime;
use chrono::offset::Utc;
use conventional_commit_parser::{commit::CommitType, parse};
use git2::{Oid, Reference, Repository};
use regex::Regex;
use semver::{Comparator, Op, Prerelease, Version};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::env;
use std::fmt::{Debug, Display};
use std::time;

const BRANCH_NAME_ID: &str = "BranchName";
const VERSION_ID: &str = "Version";
const IS_STABLE_VERSION: fn(&Version) -> bool = |version| version.pre.is_empty();
const IS_RELEASE_VERSION: fn(&&VersionSource) -> bool = |source| IS_STABLE_VERSION(&source.version);

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BranchType {
    Trunk,            // Main development branch (trunk)
    Release(Version), // Release branch (e.g., release/1.0.0)
    Other(String),    // Feature branch or any other branch type
}

enum CommitBump {
    Major,
    Minor,
    Patch,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VersionSource {
    version: Version,
    commit_id: Oid,
    is_tag: bool,
}

pub struct GitVersioner {
    repo: Repository,
    trunk_pattern: Regex,
    release_pattern: Regex,
    feature_pattern: Regex,
    feature_branch_name_limit: u64,
    version_pattern: Regex,
    prerelease_tag: String,
    patch_prerelease_tag: String,
    continuous_delivery: bool,
    is_commit_message_incrementing: bool,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct GitVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub previous_pre_releases: Vec<String>,
    pub pre_release_label: String,
    pub pre_release_label_with_dash: String,
    pub pre_release_label_name: String,
    pub pre_release_label_name_with_dash: String,
    pub pre_release_number: u64,
    pub weighted_pre_release_number: u64,
    pub build_metadata: String,
    pub full_build_meta_data: String,
    pub major_minor_patch: String,
    pub sem_ver: String,
    pub rolling_sem_ver: String,
    pub assembly_sem_ver: String,
    pub assembly_sem_file_ver: String,
    pub informational_version: String,
    pub full_sem_ver: String,
    pub branch_name: String,
    pub escaped_branch_name: String,
    pub sha: String,
    pub short_sha: String,
    pub version_source_sha: String,
    pub major_minor_patch_version_source_sha: String,
    pub commits_since_version_source: u64,
    pub commit_date: String,
    pub commit_year: String,
    pub commit_month: String,
    pub commit_day: String,
    pub cal_ver_year: String,
    pub cal_ver_month: String,
    pub cal_ver_day: String,
    pub cal_ver_minor: u64,
    pub uncommitted_changes: u64,
}

struct FoundBranch {
    branch_type: BranchType,
    distance: i64,
}

impl GitVersioner {
    pub fn calculate_version<T: Configuration>(config: &T) -> Result<GitVersion> {
        let versioner = Self::new(config)?;

        let head = versioner.head()?;
        let branch_name = Self::branch_name_for(&head)?;
        let branch_type_at_head = versioner.determine_branch_type_by_name(&branch_name);

        let (mut version, source, major_minor_patch_source, mut prerelease_weight) =
            match branch_type_at_head {
                BranchType::Trunk => versioner.calculate_version_for_trunk(),
                BranchType::Release(version) => versioner.calculate_version_for_release(&version),
                BranchType::Other(name) => versioner.calculate_version_for_feature(&name),
            }?;

        if *config.as_release() {
            version.pre = Prerelease::EMPTY;
            prerelease_weight = PRERELEASE_WEIGHT_TAG;
        }

        let head_commit = head.peel_to_commit()?;
        let commit_year = Self::commit_year_for(&head_commit);
        let cal_ver_date = versioner.calculate_cal_ver_date_for(&version, &head_commit)?;
        let cal_ver_minor = versioner.calculate_cal_ver_minor_for(
            &commit_year,
            &version,
            &source,
            head_commit.id(),
        )?;
        let previous_pre_releases = versioner.previous_pre_releases_for(&version)?;

        Ok(GitVersion::new(
            version,
            previous_pre_releases,
            branch_name,
            source.commit_id,
            major_minor_patch_source.commit_id,
            prerelease_weight,
            head,
            cal_ver_date,
            cal_ver_minor,
            config.assembly_informational_format(),
        ))
    }

    fn new<T: Configuration>(config: &T) -> Result<GitVersioner> {
        let versioner = Self {
            repo: Repository::open(config.path())?,
            trunk_pattern: Regex::new(config.main_branch())?,
            release_pattern: Regex::new(config.release_branch())?,
            feature_pattern: Regex::new(config.feature_branch())?,
            feature_branch_name_limit: *config.feature_branch_name_limit(),
            version_pattern: Regex::new(&format!("^{}(?<Version>.+)", config.tag_prefix()))?,
            prerelease_tag: config.pre_release_tag().to_string(),
            patch_prerelease_tag: config.patch_pre_release_tag().to_string(),
            continuous_delivery: *config.continuous_delivery(),
            is_commit_message_incrementing: match config.commit_message_incrementing() {
                "Enabled" => true,
                "Disabled" => false,
                v => panic!(
                    r#"Invalid value "{}" for {}. Should be "Enabled" or "Disabled"."#,
                    v,
                    stringcase::pascal_case(get_method_name(T::commit_message_incrementing))
                ),
            },
        };
        Ok(versioner)
    }

    fn head(&self) -> Result<Reference<'_>, git2::Error> {
        self.repo.head()
    }

    fn branch_name_for(reference: &Reference) -> Result<String> {
        if !reference.is_branch() {
            return Ok(NO_BRANCH_NAME.to_string());
        }

        match reference.shorthand() {
            Err(_) => Err(anyhow!("Name for branch could not be determined")),
            Ok(name) => Ok(name.to_string()),
        }
    }

    fn determine_branch_type_by_name(&self, name: &str) -> BranchType {
        if self.trunk_pattern.is_match(name) {
            return BranchType::Trunk;
        }

        if let Some(captures) = self.release_pattern.captures(name)
            && let Some(branch_name) = captures.name(BRANCH_NAME_ID)
            && let Some(version) =
                self.version_matching_in(Self::loose(branch_name.as_str()), &IS_STABLE_VERSION)
        {
            return BranchType::Release(version);
        }

        if let Some(captures) = self.feature_pattern.captures(name)
            && let Some(branch_name) = captures.name(BRANCH_NAME_ID)
        {
            return BranchType::Other(branch_name.as_str().to_string());
        }

        BranchType::Other(name.to_string())
    }

    fn escaped(name: &str) -> String {
        const ESCAPE_CHARACTER: &str = "-";
        name.replace(|c: char| !c.is_alphanumeric(), ESCAPE_CHARACTER)
    }

    fn escaped_feature_branch_name(&self, name: &str) -> String {
        let escaped = Self::escaped(name);
        match self.feature_branch_name_limit {
            0 => escaped,
            limit => escaped.chars().take(limit as usize).collect(),
        }
    }

    fn version_tags_matching<F>(&self, condition: &F) -> Result<HashSet<VersionSource>>
    where
        F: Fn(&Version) -> bool,
    {
        let mut version_tags = HashSet::new();
        let tag_names = self.repo.tag_names(None)?;
        for tag_name in tag_names.iter().flatten() {
            if let Some(tag_name) = tag_name
                && let Some(version) = self.version_matching_in(tag_name, condition)
                && let Some(commit_id) = self.tag_id_for(tag_name)
            {
                version_tags.insert(VersionSource {
                    version,
                    commit_id,
                    is_tag: true,
                });
            }
        }

        Ok(version_tags)
    }

    fn version_matching_in<T: AsRef<str>, F>(&self, name: T, condition: &F) -> Option<Version>
    where
        F: Fn(&Version) -> bool,
    {
        if let Some(captures) = self.version_pattern.captures(name.as_ref())
            && let Some(version_str) = captures.name(VERSION_ID)
            && let Ok(version) = Version::parse(version_str.as_str())
            && condition(&version)
        {
            return Some(version);
        }
        None
    }

    fn previous_pre_releases_for(&self, version: &Version) -> Result<Vec<String>> {
        if !version.pre.is_empty() {
            return Ok(Vec::new());
        }

        let mut matching_tags = Vec::new();
        let tag_names = self.repo.tag_names(None)?;
        for tag_name in tag_names.iter().flatten() {
            if let Some(tag_name) = tag_name
                && let Some(tag_version) = self.version_matching_in(tag_name, &|tag_version| {
                    tag_version.major == version.major
                        && tag_version.minor == version.minor
                        && tag_version.patch == version.patch
                        && !tag_version.pre.is_empty()
                })
            {
                matching_tags.push((tag_version, tag_name.to_string()));
            }
        }

        matching_tags.sort_by(|(left_version, left_name), (right_version, right_name)| {
            left_version
                .cmp(right_version)
                .then_with(|| left_name.cmp(right_name))
        });

        Ok(matching_tags
            .into_iter()
            .map(|(_, tag_name)| tag_name)
            .collect())
    }

    fn loose<S: AsRef<str> + ToString>(semantic_version_string: S) -> String {
        let version_string = semantic_version_string.as_ref();
        let meta_start = version_string
            .find(['-', '+'])
            .unwrap_or(version_string.len());
        let base = &version_string[..meta_start];
        let rest = &version_string[meta_start..];

        let components: Vec<&str> = base.split('.').collect();

        match components.len() {
            2 => format!("{base}.0{rest}"),
            _ => semantic_version_string.to_string(),
        }
    }

    fn tag_id_for(&self, name: &str) -> Option<Oid> {
        match self.repo.revparse_single(&format!("refs/tags/{name}")) {
            Ok(tag_obj) => match tag_obj.as_tag() {
                Some(tag) => Some(tag.target_id()),
                None => Some(tag_obj.id()),
            },
            Err(_) => None,
        }
    }

    fn calculate_cal_ver_minor_for(
        &self,
        year: &str,
        version: &Version,
        source: &VersionSource,
        head_id: Oid,
    ) -> Result<u64> {
        let mut releases = HashSet::new();
        let tag_names = self.repo.tag_names(None)?;

        for tag_name in tag_names.iter().flatten() {
            if let Some(tag_name) = tag_name
                && let Some(tag_version) = self.version_matching_in(tag_name, &IS_STABLE_VERSION)
                && let Some(commit_id) = self.tag_id_for(tag_name)
                && let Ok(commit) = self.repo.find_commit(commit_id)
                && Self::commit_year_for(&commit) == year
                && (tag_version.major, tag_version.minor) < (version.major, version.minor)
            {
                releases.insert((tag_version.major, tag_version.minor));
            }
        }

        if version.patch > 0
            && let Some(line_cal_ver_minor) =
                self.cal_ver_minor_for_stable_major_minor_line(version.major, version.minor)?
        {
            return Ok(line_cal_ver_minor);
        }

        let current_slot = if version.pre.is_empty()
            && source.commit_id == head_id
            && self.has_prior_pre_release_for_same_major_minor_in_year(
                head_id,
                year,
                version.major,
                version.minor,
            )? {
            2
        } else {
            1
        };

        Ok((releases.len() + current_slot) as u64)
    }

    fn calculate_cal_ver_date_for(
        &self,
        version: &Version,
        head_commit: &git2::Commit,
    ) -> Result<DateTime<Utc>> {
        let date_time = if version.patch > 0 {
            self.feature_release_date_time_for_patch_release(version)?
                .unwrap_or_else(|| Self::commit_date_time_for(head_commit))
        } else {
            Self::commit_date_time_for(head_commit)
        };
        Ok(date_time)
    }

    fn feature_release_date_time_for_patch_release(
        &self,
        version: &Version,
    ) -> Result<Option<DateTime<Utc>>> {
        let tag_names = self.repo.tag_names(None)?;

        for tag_name in tag_names.iter().flatten() {
            if let Some(tag_name) = tag_name
                && let Some(tag_version) = self.version_matching_in(tag_name, &IS_STABLE_VERSION)
                && tag_version.major == version.major
                && tag_version.minor == version.minor
                && tag_version.patch == 0
                && let Some(commit_id) = self.tag_id_for(tag_name)
                && let Ok(commit) = self.repo.find_commit(commit_id)
            {
                return Ok(Some(Self::commit_date_time_for(&commit)));
            }
        }

        Ok(None)
    }

    fn cal_ver_minor_for_stable_major_minor_line(
        &self,
        major: u64,
        minor: u64,
    ) -> Result<Option<u64>> {
        let tag_names = self.repo.tag_names(None)?;
        let mut line_releases = Vec::new();

        for tag_name in tag_names.iter().flatten() {
            if let Some(tag_name) = tag_name
                && let Some(tag_version) = self.version_matching_in(tag_name, &IS_STABLE_VERSION)
                && tag_version.major == major
                && tag_version.minor == minor
                && let Some(commit_id) = self.tag_id_for(tag_name)
                && let Ok(commit) = self.repo.find_commit(commit_id)
            {
                line_releases.push((tag_version, Self::commit_year_for(&commit)));
            }
        }

        let Some((_, line_year)) = line_releases
            .into_iter()
            .min_by(|(left, _), (right, _)| left.cmp(right))
        else {
            return Ok(None);
        };

        let mut earlier_releases_in_line_year = HashSet::new();
        for tag_name in tag_names.iter().flatten() {
            if let Some(tag_name) = tag_name
                && let Some(tag_version) = self.version_matching_in(tag_name, &IS_STABLE_VERSION)
                && (tag_version.major, tag_version.minor) < (major, minor)
                && let Some(commit_id) = self.tag_id_for(tag_name)
                && let Ok(commit) = self.repo.find_commit(commit_id)
                && Self::commit_year_for(&commit) == line_year
            {
                earlier_releases_in_line_year.insert((tag_version.major, tag_version.minor));
            }
        }

        Ok(Some((earlier_releases_in_line_year.len() + 1) as u64))
    }

    fn has_prior_pre_release_for_same_major_minor_in_year(
        &self,
        head_id: Oid,
        year: &str,
        major: u64,
        minor: u64,
    ) -> Result<bool> {
        let mut revision_walk = self.repo.revwalk()?;
        revision_walk.push(head_id)?;
        revision_walk.set_sorting(git2::Sort::TOPOLOGICAL)?;

        for oid in revision_walk.skip(1) {
            let commit = self.repo.find_commit(oid?)?;
            if Self::commit_year_for(&commit) != year {
                continue;
            }

            if let Ok(message) = commit.message()
                && let Ok(version) = Version::parse(message.trim())
                && version.major == major
                && version.minor == minor
                && !version.pre.is_empty()
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn commit_year_for(commit: &git2::Commit) -> String {
        Self::commit_date_time_for(commit).format("%Y").to_string()
    }

    fn commit_date_time_for(commit: &git2::Commit) -> DateTime<Utc> {
        let seconds_since_epoch = time::Duration::from_secs(commit.time().seconds() as u64);
        (time::UNIX_EPOCH + seconds_since_epoch).into()
    }

    fn version_branches(&self) -> Result<HashSet<VersionSource>> {
        let mut version_branches = HashSet::new();

        let branches = self.repo.branches(Some(git2::BranchType::Local))?;
        for branch in branches {
            let (branch, _) = branch?;
            if let Some(name) = branch.name()?
                && let BranchType::Release(version) = self.determine_branch_type_by_name(name)
            {
                let commit = branch.get().peel_to_commit()?;
                version_branches.insert(VersionSource {
                    version,
                    commit_id: commit.id(),
                    is_tag: false,
                });
            }
        }

        Ok(version_branches)
    }

    fn remote_version_branches(&self) -> Result<HashSet<VersionSource>> {
        let mut version_branches = HashSet::new();

        for remote in self.repo.remotes()?.iter().flatten().flatten() {
            let branches = self.repo.branches(Some(git2::BranchType::Remote))?;
            for branch in branches {
                let (branch, _) = branch?;
                if let Some(name) = branch.name()? {
                    let name = name.replace(&format!("{remote}/"), "");
                    if let BranchType::Release(version) = self.determine_branch_type_by_name(&name)
                    {
                        let commit = branch.get().peel_to_commit()?;
                        version_branches.insert(VersionSource {
                            version,
                            commit_id: commit.id(),
                            is_tag: false,
                        });
                    }
                }
            }
        }

        Ok(version_branches)
    }

    fn calculate_version_for_trunk(&self) -> Result<(Version, VersionSource, VersionSource, u64)> {
        let source = self.find_trunk_version_source()?.unwrap_or(no_source());
        let major_minor_patch_source = source.clone();
        let head_id = self.repo.head()?.peel_to_commit()?.id();

        let merge_base_oid = self.merge_base(head_id, source.commit_id)?;
        if head_id == merge_base_oid {
            return Ok(Self::version_from(&source, PRERELEASE_WEIGHT_MAIN));
        }

        let mut version = source.version.clone();

        if !self.is_commit_message_incrementing {
            version.minor += 1;
            version.patch = 0;
        } else {
            match self.determine_bump_between(head_id, merge_base_oid)? {
                CommitBump::Major => {
                    if version.major == 0 {
                        version.minor += 1;
                        version.patch = 0;
                    } else {
                        version.major += 1;
                        version.minor = 0;
                        version.patch = 0;
                    }
                }
                CommitBump::Minor => {
                    version.minor += 1;
                    version.patch = 0;
                }
                CommitBump::Patch => {
                    if version.major == 0 && version.minor == 0 {
                        version.minor += 1;
                        version.patch = 0;
                    } else {
                        version.patch += 1;
                    }
                }
            }
        }

        let (pre_release_number, source) = match self.continuous_delivery {
            true => {
                let highest_pre_release = self.find_latest_matching_pre_release(&version)?;
                let reference_pre_release = highest_pre_release.unwrap_or((0, source));
                (reference_pre_release.0 + 1, reference_pre_release.1)
            }
            false => {
                let commit_count = self.count_commits_between(head_id, merge_base_oid)?;
                (commit_count, source)
            }
        };

        version.pre = self.pre_release(&version, pre_release_number)?;
        Ok((
            version,
            source,
            major_minor_patch_source,
            PRERELEASE_WEIGHT_MAIN,
        ))
    }

    fn find_latest_matching_pre_release(
        &self,
        version: &Version,
    ) -> Result<Option<(i64, VersionSource)>> {
        let is_matching_pre_release = |pre: &Version| {
            !pre.pre.is_empty()
                && pre.major == version.major
                && pre.minor == version.minor
                && pre.patch == version.patch
        };

        let pre_release_versions = self.version_tags_matching(&is_matching_pre_release)?;

        let highest_prerelease = pre_release_versions
            .into_iter()
            .filter_map(|source| {
                self.extract_pre_release_number(&source.version)
                    .map(|number| (number, source))
            })
            .max_by_key(|(number, _)| *number);
        Ok(highest_prerelease)
    }

    fn extract_pre_release_number(&self, version: &Version) -> Option<i64> {
        let pre = version.pre.as_str();

        let pre_release_tag = if version.patch > 0 && !self.patch_prerelease_tag.is_empty() {
            &self.patch_prerelease_tag
        } else {
            &self.prerelease_tag
        };

        let expected_prefix = format!("{}.", pre_release_tag);
        if !pre.starts_with(&expected_prefix) {
            return None;
        }

        let integer_part = &pre[expected_prefix.len()..];
        integer_part.parse::<i64>().ok()
    }

    fn pre_release(&self, version: &Version, count: i64) -> Result<Prerelease> {
        let pre_release_tag = if version.patch > 0 && !self.patch_prerelease_tag.is_empty() {
            &self.patch_prerelease_tag
        } else {
            &self.prerelease_tag
        };

        Ok(Prerelease::new(&format!("{}.{}", pre_release_tag, count))?)
    }

    fn calculate_version_for_release(
        &self,
        release_version: &Version,
    ) -> Result<(Version, VersionSource, VersionSource, u64)> {
        let head_id = self.repo.head()?.peel_to_commit()?.id();
        let current_version = major_minor_comparator(release_version.major, release_version.minor);

        let previous_version = if release_version.minor > 0 {
            major_minor_comparator(release_version.major, release_version.minor - 1)
        } else {
            none_comparator()
        };

        if let Some(source) = self.find_latest_version_source(false, &current_version)? {
            let merge_base_oid = self.merge_base(head_id, source.commit_id)?;
            if head_id == merge_base_oid {
                return Ok(Self::version_from(&source, PRERELEASE_WEIGHT_RELEASE));
            }

            let mut new_version = source.version.clone();
            new_version.patch += 1;
            let major_minor_patch_source = source.clone();

            let (pre_release_number, source) = match self.continuous_delivery {
                true => {
                    let highest_pre_release =
                        self.find_latest_matching_pre_release(&new_version)?;
                    let reference_pre_release = highest_pre_release.unwrap_or((0, source));
                    (reference_pre_release.0 + 1, reference_pre_release.1)
                }
                false => {
                    let commit_count = self.count_commits_between(head_id, merge_base_oid)?;
                    (commit_count, source)
                }
            };
            new_version.pre = self.pre_release(&new_version, pre_release_number)?;

            Ok((
                new_version,
                source,
                major_minor_patch_source,
                PRERELEASE_WEIGHT_RELEASE,
            ))
        } else if let Some(source) = self.find_latest_version_source(true, &previous_version)? {
            let merge_base_oid = self.merge_base(head_id, source.commit_id)?;
            if head_id == merge_base_oid {
                return Ok(Self::version_from(&source, PRERELEASE_WEIGHT_RELEASE));
            }
            let major_minor_patch_source = source.clone();

            let (pre_release_number, source) = match self.continuous_delivery {
                true => {
                    let highest_pre_release =
                        self.find_latest_matching_pre_release(release_version)?;
                    let reference_pre_release = highest_pre_release.unwrap_or((0, source));
                    (reference_pre_release.0 + 1, reference_pre_release.1)
                }
                false => {
                    let commit_count = self.count_commits_between(head_id, merge_base_oid)?;
                    (commit_count, source)
                }
            };

            let mut new_version = release_version.clone();
            new_version.patch += 0;
            new_version.pre = self.pre_release(&new_version, pre_release_number)?;
            Ok((
                new_version,
                source,
                major_minor_patch_source,
                PRERELEASE_WEIGHT_RELEASE,
            ))
        } else {
            let version = release_version.clone();
            let source = VersionSource {
                version,
                commit_id: Oid::ZERO_SHA1,
                is_tag: false,
            };
            let major_minor_patch_source = source.clone();

            let (pre_release_number, source) = match self.continuous_delivery {
                true => {
                    let highest_pre_release =
                        self.find_latest_matching_pre_release(&source.version)?;
                    let reference_pre_release = highest_pre_release.unwrap_or((0, source));
                    (reference_pre_release.0 + 1, reference_pre_release.1)
                }
                false => {
                    let mut found_branches = self.find_all_source_branches(head_id)?;
                    found_branches.sort_by(|a, b| a.branch_type.cmp(&b.branch_type));
                    let closest_branch = found_branches.first().unwrap();
                    let commit_count = closest_branch.distance;
                    (commit_count, source)
                }
            };

            let mut version = source.version.clone();
            version.pre = self.pre_release(&version, pre_release_number)?;
            Ok((
                version,
                source,
                major_minor_patch_source,
                PRERELEASE_WEIGHT_RELEASE,
            ))
        }
    }

    fn merge_base(&self, head_id: Oid, source_id: Oid) -> Result<Oid> {
        Ok(if source_id.is_zero() {
            source_id
        } else {
            self.repo.merge_base(head_id, source_id)?
        })
    }

    fn calculate_version_for_feature(
        &self,
        name: &str,
    ) -> Result<(Version, VersionSource, VersionSource, u64)> {
        let head_id = self.repo.head()?.peel_to_commit()?.id();
        let mut found_branches = self.find_all_source_branches(head_id)?;

        found_branches.sort_by(|a, b| {
            a.distance
                .cmp(&b.distance)
                .then_with(|| a.branch_type.cmp(&b.branch_type))
        });
        let closest_branch = found_branches.first();
        let fallback = (
            Version::new(0, 1, 0),
            VersionSource {
                version: Version::new(0, 1, 0),
                commit_id: Oid::ZERO_SHA1,
                is_tag: false,
            },
            VersionSource {
                version: Version::new(0, 1, 0),
                commit_id: Oid::ZERO_SHA1,
                is_tag: false,
            },
            0,
        );

        let base = match closest_branch {
            None => Ok(fallback.clone()),
            Some(found_branch) => match &found_branch.branch_type {
                BranchType::Trunk => self.calculate_version_for_trunk(),
                BranchType::Release(version) => self.calculate_version_for_release(version),
                BranchType::Other(name) => panic!("Unexpected branch type: {name}"),
            },
        }
        .unwrap_or(fallback);

        let distance = match closest_branch {
            None => self.count_commits_between(head_id, Oid::ZERO_SHA1)?,
            Some(branch) => branch.distance,
        };

        if distance == 0 {
            return Ok(base);
        }

        let (mut base_version, source, major_minor_patch_source, _) = base;

        base_version.pre = Prerelease::new(&format!(
            "{}.{}",
            self.escaped_feature_branch_name(name),
            distance
        ))?;
        Ok((
            base_version,
            source,
            major_minor_patch_source,
            PRERELEASE_WEIGHT_FEATURE,
        ))
    }

    fn find_all_source_branches(&self, count_reference: Oid) -> Result<Vec<FoundBranch>> {
        let mut found_branches = Vec::new();

        let branches = self.repo.branches(None)?;
        for branch in branches {
            let (branch, branch_type) = branch?;
            let cleaned_name = match branch_type {
                git2::BranchType::Local => branch.name()?,
                git2::BranchType::Remote => {
                    let branch_name = branch.name()?.unwrap();
                    match branch_name.split_once('/') {
                        None => return Err(anyhow!("Unexpected remote branch: {}", branch_name)),
                        Some((_, name)) => Some(name),
                    }
                }
            };
            if let Some(name) = cleaned_name {
                let branch_type = self.determine_branch_type_by_name(name);
                if let BranchType::Other(_) = branch_type {
                    continue;
                }

                let branch_id = branch.get().peel_to_commit()?.id();
                let merge_base = self.merge_base(count_reference, branch_id)?;
                let distance = self.count_commits_between(count_reference, merge_base)?;

                found_branches.push(FoundBranch {
                    branch_type,
                    distance,
                });
            }
        }
        Ok(found_branches)
    }

    fn count_commits_between(&self, from: Oid, to: Oid) -> Result<i64> {
        let mut revision_walk = self.repo.revwalk()?;
        revision_walk.push(from)?;
        revision_walk.set_sorting(git2::Sort::TOPOLOGICAL)?;
        let mut count = 0;
        for oid in revision_walk {
            let oid = oid?;
            if oid == to {
                break; // Stop counting when the specific commit is reached
            }
            count += 1;
        }

        Ok(count)
    }

    fn determine_bump_between(&self, from: Oid, to: Oid) -> Result<CommitBump> {
        let mut revision_walk = self.repo.revwalk()?;
        revision_walk.push(from)?;
        revision_walk.set_sorting(git2::Sort::TOPOLOGICAL)?;
        let mut commit_bump = CommitBump::Patch;
        for oid in revision_walk {
            let oid = oid?;
            if oid == to {
                break; // Stop counting when the specific commit is reached
            }
            if let Ok(commit) = self.repo.find_commit(oid)
                && let Ok(message) = commit.message()
                && let Ok(conventional_commit) = parse(message.trim())
            {
                if conventional_commit.is_breaking_change {
                    return Ok(CommitBump::Major);
                }
                if let CommitBump::Patch = commit_bump
                    && let CommitType::Feature = conventional_commit.commit_type
                {
                    commit_bump = CommitBump::Minor;
                }
            }
        }

        Ok(commit_bump)
    }

    fn find_trunk_version_source(&self) -> Result<Option<VersionSource>> {
        self.find_latest_version_source(true, &any_comparator())
    }

    fn find_latest_version_source(
        &self,
        track_release_branches: bool,
        comparator: &Comparator,
    ) -> Result<Option<VersionSource>> {
        let sources = if track_release_branches {
            self.version_tags_matching(&IS_STABLE_VERSION)?
                .into_iter()
                .chain(self.version_branches()?)
                .chain(self.remote_version_branches()?)
                .collect()
        } else {
            self.version_tags_matching(&IS_STABLE_VERSION)?
        };

        let mut all_sources = HashSet::from([no_source()]);
        all_sources.extend(sources);

        let mut matching_tags = all_sources
            .iter()
            .filter(IS_RELEASE_VERSION)
            .filter(|source: &&VersionSource| comparator.matches(&source.version))
            .cloned()
            .collect::<Vec<_>>();

        matching_tags.sort_by(|a, b| a.version.cmp(&b.version));
        Ok(matching_tags.last().cloned())
    }

    fn version_from(
        source: &VersionSource,
        fallback_weight: u64,
    ) -> (Version, VersionSource, VersionSource, u64) {
        let prerelease_weight = if source.is_tag {
            PRERELEASE_WEIGHT_TAG
        } else {
            fallback_weight
        };
        (
            source.version.clone(),
            source.clone(),
            source.clone(),
            prerelease_weight,
        )
    }
}

fn no_source() -> VersionSource {
    VersionSource {
        version: Version::parse("0.0.0").unwrap(),
        commit_id: Oid::ZERO_SHA1,
        is_tag: false,
    }
}

fn none_comparator() -> Comparator {
    Comparator::parse("<=0.0.0-0").unwrap()
}

fn any_comparator() -> Comparator {
    Comparator::parse(">=0").unwrap()
}

fn major_minor_comparator(major: u64, minor: u64) -> Comparator {
    Comparator {
        op: Op::Exact,
        major,
        minor: Some(minor),
        patch: None,
        pre: Prerelease::EMPTY,
    }
}

impl GitVersion {
    #[allow(clippy::too_many_arguments)]
    fn new(
        version: Version,
        previous_pre_releases: Vec<String>,
        branch_name: String,
        source: Oid,
        major_minor_patch_source: Oid,
        prerelease_weight: u64,
        head: Reference,
        cal_ver_date: DateTime<Utc>,
        cal_ver_minor: u64,
        assembly_informational_format: &str,
    ) -> Self {
        let pre_release_number = version
            .pre
            .as_str()
            .split('.')
            .nth(1)
            .unwrap_or("0")
            .parse()
            .unwrap();

        let weighted_pre_release_number = pre_release_number + prerelease_weight;

        let commit = head.peel_to_commit().unwrap();
        let sha = commit.id().to_string();
        let short_sha = sha[..7].to_string();
        let commit_date_time = GitVersioner::commit_date_time_for(&commit);
        let commit_date = commit_date_time.format("%Y-%m-%d").to_string();
        let commit_year = commit_date_time.format("%Y").to_string();
        let commit_month = commit_date_time.format("%m").to_string();
        let commit_day = commit_date_time.format("%d").to_string();

        let version_source_sha = if source.is_zero() {
            "".to_string()
        } else {
            source.to_string()
        };
        let major_minor_patch_version_source_sha = if major_minor_patch_source.is_zero() {
            "".to_string()
        } else {
            major_minor_patch_source.to_string()
        };
        let major_minor_patch = format!("{}.{}.{}", version.major, version.minor, version.patch);
        let pre_release_label_name = version
            .pre
            .as_str()
            .split('.')
            .next()
            .unwrap_or("")
            .to_string();
        let pre_release_label_name_with_dash = if version.pre.is_empty() {
            "".to_string()
        } else {
            format!("-{pre_release_label_name}")
        };
        let rolling_sem_ver = format!("{major_minor_patch}{pre_release_label_name_with_dash}");

        let mut result = Self {
            major: version.major,
            minor: version.minor,
            patch: version.patch,
            previous_pre_releases,
            major_minor_patch,
            pre_release_label: version.pre.to_string(),
            pre_release_label_with_dash: if version.pre.is_empty() {
                "".to_string()
            } else {
                format!("-{}", version.pre.as_str())
            },
            pre_release_label_name,
            pre_release_label_name_with_dash,
            pre_release_number,
            weighted_pre_release_number,
            build_metadata: version.build.to_string(),
            sem_ver: version.to_string(),
            rolling_sem_ver,
            assembly_sem_ver: format!("{}.{}.{}.0", version.major, version.minor, version.patch),
            assembly_sem_file_ver: format!(
                "{}.{}.{}.{}",
                version.major, version.minor, version.patch, weighted_pre_release_number
            ),
            full_sem_ver: version.to_string(),
            informational_version: version.to_string(),
            escaped_branch_name: GitVersioner::escaped(&branch_name),
            sha,
            short_sha,
            version_source_sha,
            major_minor_patch_version_source_sha,
            commits_since_version_source: 0,
            commit_date,
            commit_year,
            commit_month,
            commit_day,
            cal_ver_year: cal_ver_date.format("%Y").to_string(),
            cal_ver_month: cal_ver_date.format("%m").to_string(),
            cal_ver_day: cal_ver_date.format("%d").to_string(),
            cal_ver_minor,
            branch_name,
            full_build_meta_data: "".to_string(),
            uncommitted_changes: 0,
        };

        result.informational_version = result.format(assembly_informational_format);
        result
    }

    fn format(&self, format: &str) -> String {
        let mut values = std::collections::HashMap::new();
        if let Ok(serialized) = serde_json::to_value(self)
            && let Some(entries) = serialized.as_object()
        {
            for (key, raw_value) in entries {
                let value = match raw_value {
                    serde_json::Value::String(value) => value.clone(),
                    _ => raw_value.to_string(),
                };
                values.insert(key.clone(), value);
            }
        }

        let expression_pattern = Regex::new(r"\{([^{}]+)}").unwrap();
        expression_pattern
            .replace_all(format, |captures: &regex::Captures<'_>| {
                let whole = captures.get(0).map(|m| m.as_str()).unwrap_or_default();
                let expression = captures.get(1).map(|m| m.as_str()).unwrap_or_default();
                Self::resolve_expression(expression, &values).unwrap_or_else(|| whole.to_string())
            })
            .into_owned()
    }

    fn resolve_expression(
        expression: &str,
        values: &std::collections::HashMap<String, String>,
    ) -> Option<String> {
        let (name, fallback) = match expression.split_once("??") {
            Some((name, fallback)) => (name.trim(), Some(fallback.trim())),
            None => (expression.trim(), None),
        };

        Self::resolve_atom(name, values).or_else(|| {
            fallback.and_then(|fallback| {
                Self::resolve_atom(fallback, values).or_else(|| Some(fallback.to_string()))
            })
        })
    }

    fn resolve_atom(
        atom: &str,
        values: &std::collections::HashMap<String, String>,
    ) -> Option<String> {
        if let Some(env_name) = atom.strip_prefix("env:") {
            let env_name = env_name.trim();
            if env_name.is_empty() {
                return None;
            }
            return env::var(env_name).ok();
        }

        values.get(atom).cloned()
    }
}

impl Display for GitVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("{} ({})", self.full_sem_ver, self.branch_name))
    }
}

fn get_method_name<R, O, F>(_: F) -> &'static str
where
    F: for<'a> Fn(&'a R) -> &'a O,
    O: ?Sized,
{
    let full_name = std::any::type_name::<F>();
    full_name.rsplit("::").next().unwrap_or(full_name)
}
