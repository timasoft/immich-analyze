use crate::{config::ProcessingContext, utils::human_text};
use chrono::{Datelike as _, Month, NaiveDate};
use log::{debug, warn};
use uuid::Uuid;

/// Default for [`PromptContext::tag_limit`] and `--limit-tags`, in characters.
pub const DEFAULT_TAG_LIMIT: usize = 300;

/// Placed between tags in the prompt; counts toward the tag limit.
const TAG_SEPARATOR: &str = ", ";

pub struct PromptContext {
    pub base_prompt: String,
    pub created_at: Option<String>,
    pub location: Option<String>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub exif_description: Option<String>,
    pub exposure_time: Option<String>,
    pub f_number: Option<f64>,
    pub focal_length: Option<f64>,
    pub iso: Option<u32>,
    pub rating: Option<i8>,
    pub time_zone: Option<String>,
    pub original_file_name: Option<String>,
    pub asset_type: Option<String>,
    pub people: Vec<(String, Option<u32>)>,
    pub tags: Vec<String>,
    /// Maximum characters of joined tag text in the prompt, see
    /// [`PromptContext::selected_tags`]. `0` includes every tag unfiltered.
    pub tag_limit: usize,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub mime_type: Option<String>,
}

impl PromptContext {
    #[must_use]
    pub fn new(base_prompt: &str) -> Self {
        Self {
            base_prompt: base_prompt.to_owned(),
            created_at: None,
            location: None,
            camera_make: None,
            camera_model: None,
            lens_model: None,
            exif_description: None,
            exposure_time: None,
            f_number: None,
            focal_length: None,
            iso: None,
            rating: None,
            time_zone: None,
            original_file_name: None,
            asset_type: None,
            people: Vec::new(),
            tags: Vec::new(),
            tag_limit: DEFAULT_TAG_LIMIT,
            width: None,
            height: None,
            mime_type: None,
        }
    }

    #[must_use]
    pub fn with_created_at(mut self, date: Option<String>) -> Self {
        self.created_at = date;
        self
    }

    #[must_use]
    pub fn with_location(mut self, location: Option<String>) -> Self {
        self.location = location;
        self
    }

    #[must_use]
    pub fn with_camera_info(mut self, make: Option<String>, model: Option<String>) -> Self {
        self.camera_make = make;
        self.camera_model = model;
        self
    }

    #[must_use]
    pub fn with_exif_description(mut self, desc: Option<String>) -> Self {
        self.exif_description = desc;
        self
    }

    #[must_use]
    pub fn with_lens_model(mut self, lens: Option<String>) -> Self {
        self.lens_model = lens;
        self
    }

    #[must_use]
    pub fn with_exposure_settings(
        mut self,
        exposure_time: Option<String>,
        f_number: Option<f64>,
        focal_length: Option<f64>,
        iso: Option<u32>,
    ) -> Self {
        self.exposure_time = exposure_time;
        self.f_number = f_number;
        self.focal_length = focal_length;
        self.iso = iso;
        self
    }

    #[must_use]
    pub const fn with_rating(mut self, rating: Option<i8>) -> Self {
        self.rating = rating;
        self
    }

    #[must_use]
    pub fn with_time_zone(mut self, tz: Option<String>) -> Self {
        self.time_zone = tz;
        self
    }

    #[must_use]
    pub fn with_file_info(
        mut self,
        original_file_name: Option<String>,
        asset_type: Option<String>,
    ) -> Self {
        self.original_file_name = original_file_name;
        self.asset_type = asset_type;
        self
    }

    #[must_use]
    pub fn with_people(mut self, people: Vec<(String, Option<u32>)>) -> Self {
        self.people = people;
        self
    }

    #[must_use]
    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    /// Sets the maximum characters of joined tag text; `0` disables filtering and the limit.
    #[must_use]
    pub const fn with_tag_limit(mut self, tag_limit: usize) -> Self {
        self.tag_limit = tag_limit;
        self
    }

    /// Returns the tags that go into the prompt, in their original order.
    ///
    /// With a non-zero [`PromptContext::tag_limit`], tags that are entirely a date
    /// (`2024-03-15` or `2024/March`) are dropped first. Whole tags are then taken while the
    /// joined text, separators included, stays within the limit in characters (not bytes). A
    /// tag that does not fit is skipped and later, shorter tags can still be taken. Tags are
    /// never cut. With a limit of `0`, every tag is returned.
    #[must_use]
    pub fn selected_tags(&self) -> Vec<&str> {
        let all_tags = self.tags.iter().map(String::as_str);
        if self.tag_limit == 0 {
            return all_tags.collect();
        }

        let mut selected = Vec::new();
        let mut used = 0_usize;
        for tag in all_tags.filter(|tag| !is_date_tag(tag)) {
            let separator = if selected.is_empty() {
                0
            } else {
                TAG_SEPARATOR.chars().count()
            };
            let needed = used
                .saturating_add(separator)
                .saturating_add(tag.chars().count());
            if needed <= self.tag_limit {
                selected.push(tag);
                used = needed;
            }
        }
        selected
    }

    #[must_use]
    pub fn with_resolution(mut self, width: Option<i32>, height: Option<i32>) -> Self {
        self.width = width.and_then(|w| u32::try_from(w).ok());
        self.height = height.and_then(|height_val| u32::try_from(height_val).ok());
        self
    }

    #[must_use]
    pub fn with_mime_type(mut self, mime: Option<String>) -> Self {
        self.mime_type = mime;
        self
    }

    #[must_use]
    pub fn build_enriched_prompt(&self) -> String {
        let mut context_parts = Vec::new();

        if let Some(asset_type) = &self.asset_type {
            let desc = match self.mime_type.as_deref() {
                Some("image/dng") => "RAW photo (DNG)".to_owned(),
                Some(mime) if mime.starts_with("image/") => {
                    format!("{} photo", mime[6..].to_uppercase())
                }
                Some(mime) if mime.starts_with("video/") => {
                    format!("{} video", mime[6..].to_uppercase())
                }
                _ => asset_type.clone(),
            };
            context_parts.push(format!("Asset type: {desc}"));
        }

        if let (Some(width), Some(height_val)) = (self.width, self.height) {
            context_parts.push(format!("Resolution: {width}×{height_val}"));
        }

        if let Some(date) = &self.created_at {
            context_parts.push(format!("Date taken: {date}"));
        }

        if let Some(tz) = &self.time_zone {
            context_parts.push(format!("Time zone: {tz}"));
        }

        if let Some(location) = &self.location {
            context_parts.push(format!("Location: {location}"));
        }

        if !self.people.is_empty() {
            let people_str: Vec<String> = self
                .people
                .iter()
                .map(|(name, age)| match age {
                    Some(age_val) if *age_val == 0 => format!("{name} (<1 year)"),
                    Some(age_val) => format!("{name} ({age_val} years)"),
                    None => name.clone(),
                })
                .collect();
            context_parts.push(format!("People: {}", people_str.join(", ")));
        }

        let tags = self.selected_tags();
        if !tags.is_empty() {
            context_parts.push(format!("Tags: {}", tags.join(TAG_SEPARATOR)));
        }

        if let Some(make) = &self.camera_make {
            let camera_info = self
                .camera_model
                .as_ref()
                .map_or_else(|| make.clone(), |model| format!("{make} {model}"));
            context_parts.push(format!("Camera: {camera_info}"));
        }

        if let Some(lens) = &self.lens_model {
            context_parts.push(format!("Lens: {lens}"));
        }

        let mut exposure_parts = Vec::new();
        if let Some(et) = &self.exposure_time {
            exposure_parts.push(format!("{et}s"));
        }
        if let Some(f_number_val) = self.f_number {
            exposure_parts.push(format!("f/{f_number_val:.1}"));
        }
        if let Some(fl) = self.focal_length {
            exposure_parts.push(format!("{fl:.0}mm"));
        }
        if let Some(iso) = self.iso {
            exposure_parts.push(format!("ISO {iso}"));
        }
        if !exposure_parts.is_empty() {
            context_parts.push(format!("Exposure: {}", exposure_parts.join(", ")));
        }

        if let Some(rating) = self.rating {
            context_parts.push(format!("Rating: {rating}/5"));
        }

        if let Some(name) = &self.original_file_name {
            context_parts.push(format!("Original filename: {name}"));
        }

        if let Some(desc) = &self.exif_description
            && !desc.is_empty()
        {
            context_parts.push(format!("Existing description: {desc}"));
        }

        if context_parts.is_empty() {
            self.base_prompt.clone()
        } else {
            let context = context_parts.join("\n");
            format!("{}\n\nAdditional context:\n{}", self.base_prompt, context)
        }
    }
}

/// Returns `true` if the whole tag is a calendar date: `YYYY-MM-DD` (e.g. `2024-03-15`) or
/// `YYYY/MonthName` (e.g. `2024/March`, full English month name, any letter case).
///
/// Tags that only contain a date or year as part of other text do not match.
fn is_date_tag(tag: &str) -> bool {
    let is_digits = |part: &str, len: usize| {
        part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit())
    };

    if let Some((year, month)) = tag.split_once('/') {
        // `Month` also parses abbreviations, so compare against the full name.
        return is_digits(year, 4)
            && month
                .parse::<Month>()
                .is_ok_and(|parsed| parsed.name().eq_ignore_ascii_case(month));
    }

    // chrono also accepts unpadded numbers and signs, so check the exact shape first.
    let mut parts = tag.split('-');
    let shape_matches = [4, 2, 2]
        .into_iter()
        .all(|len| parts.next().is_some_and(|part| is_digits(part, len)))
        && parts.next().is_none();
    shape_matches && NaiveDate::parse_from_str(tag, "%Y-%m-%d").is_ok()
}

/// Computes age at the time the photo was taken.
///
/// A February 29 birthday counts as March 1 in non-leap years.
#[must_use]
pub fn calculate_age(birth_date: Option<&str>, photo_date: Option<&str>) -> Option<u32> {
    let birth = NaiveDate::parse_from_str(birth_date?, "%Y-%m-%d").ok()?;
    let photo_str = photo_date?;
    let photo = if photo_str.len() >= 10 {
        NaiveDate::parse_from_str(&photo_str[..10], "%Y-%m-%d").ok()?
    } else {
        return None;
    };

    let age_years = photo.year().checked_sub(birth.year())?;
    let birthday_this_year = birth
        .with_year(photo.year())
        .or_else(|| NaiveDate::from_ymd_opt(photo.year(), 3, 1))?;
    if photo < birthday_this_year {
        u32::try_from(age_years.checked_sub(1)?).ok()
    } else {
        u32::try_from(age_years).ok()
    }
}

pub async fn enrich_prompt_if_needed(
    ctx: &ProcessingContext<'_>,
    asset_id: &Uuid,
) -> Option<String> {
    if !ctx.enrich_prompt {
        return None;
    }

    match ctx.immich_api_provider.get_asset_metadata(asset_id).await {
        Ok(metadata) => {
            let photo_date = metadata
                .local_date_time
                .as_deref()
                .or(metadata.file_created_at.as_deref())
                .or_else(|| {
                    metadata
                        .exif_info
                        .as_ref()
                        .and_then(|exif| exif.date_time_original.as_deref())
                });

            let people_with_ages: Vec<(String, Option<u32>)> = metadata
                .people
                .iter()
                .map(|person| {
                    let age = calculate_age(person.birth_date.as_deref(), photo_date);
                    (person.name.clone(), age)
                })
                .collect();

            let tag_values: Vec<String> =
                metadata.tags.iter().map(|tag| tag.value.clone()).collect();

            let mut context = PromptContext::new(ctx.prompt)
                .with_file_info(metadata.original_file_name, metadata.r#type)
                .with_people(people_with_ages)
                .with_tags(tag_values)
                .with_tag_limit(ctx.tag_limit)
                .with_resolution(metadata.width, metadata.height)
                .with_mime_type(metadata.original_mime_type);

            if let Some(exif) = metadata.exif_info {
                let created_at = exif.date_time_original.or(metadata.file_created_at);
                context = context.with_created_at(created_at);

                let location_parts: Vec<String> = [exif.city, exif.state, exif.country]
                    .into_iter()
                    .flatten()
                    .filter(|part| !part.is_empty())
                    .collect();

                let location = if location_parts.is_empty() {
                    None
                } else {
                    Some(location_parts.join(", "))
                };

                context = context
                    .with_location(location)
                    .with_camera_info(exif.make, exif.model)
                    .with_lens_model(exif.lens_model)
                    .with_exposure_settings(
                        exif.exposure_time,
                        exif.f_number,
                        exif.focal_length,
                        exif.iso,
                    )
                    .with_rating(exif.rating)
                    .with_time_zone(exif.time_zone)
                    // Only the human-written part: feeding the previous `[AI]` answer (or a
                    // blocked marker) back in makes re-analysis echo the old description.
                    .with_exif_description(exif.description.as_deref().and_then(human_text));
            } else {
                context = context.with_created_at(metadata.file_created_at);
            }

            let dropped = context
                .tags
                .len()
                .saturating_sub(context.selected_tags().len());
            if dropped > 0 {
                debug!(
                    "Asset {asset_id}: dropped {dropped} of {} tags from the prompt (limit: {} characters)",
                    context.tags.len(),
                    context.tag_limit
                );
            }

            Some(context.build_enriched_prompt())
        }
        Err(err) => {
            warn!("Failed to get asset metadata for enrichment of {asset_id}: {err}");
            None
        }
    }
}
