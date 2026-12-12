//! Shared headers for authenticated, non-cacheable skill downloads.
use actix_web::HttpResponse;
use desk_agent_protocol::ai_agent::skill::SkillExportFormat;

pub fn archive(name: &str, format: SkillExportFormat, bytes: Vec<u8>) -> HttpResponse {
    HttpResponse::Ok()
        .content_type(format.content_type())
        .insert_header((
            "Content-Disposition",
            format!("attachment; filename=\"{name}.{}\"", format.extension()),
        ))
        .insert_header(("Cache-Control", "no-store"))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .body(bytes)
}

pub fn icon(mime: String, bytes: Vec<u8>) -> HttpResponse {
    HttpResponse::Ok()
        .content_type(mime)
        .insert_header(("Cache-Control", "no-store"))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .insert_header(("Content-Security-Policy", "default-src 'none'"))
        .body(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_response_types() {
        let image = icon("image/png".into(), vec![1]);
        assert_eq!(
            image.headers().get("content-security-policy").unwrap(),
            "default-src 'none'"
        );
        assert_eq!(
            image.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        let file = archive("notes", SkillExportFormat::Skill, vec![2]);
        assert_eq!(
            file.headers().get("content-disposition").unwrap(),
            "attachment; filename=\"notes.skill\""
        );
    }
}
