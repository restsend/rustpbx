//! Vendor phonebook renderers.

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub number: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `YealinkIPPhoneDirectory`; Fanvil reads the same format.
    Yealink,
    /// `SnomIPPhoneDirectory`.
    Snom,
    /// Grandstream `AddressBook` (`phonebook.xml`).
    Grandstream,
    /// `name,number` with a header row.
    Csv,
}

impl Format {
    /// Map the file part of the request path to a format.
    ///
    /// Grandstream phones append `phonebook.xml` to the configured server
    /// path, hence `grandstream/phonebook.xml`.
    pub fn from_file(file: &str) -> Option<Self> {
        match file.to_ascii_lowercase().as_str() {
            "yealink.xml" | "fanvil.xml" => Some(Self::Yealink),
            "snom.xml" => Some(Self::Snom),
            "grandstream.xml" | "grandstream/phonebook.xml" => Some(Self::Grandstream),
            "phonebook.csv" | "csv" => Some(Self::Csv),
            _ => None,
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv; charset=utf-8",
            _ => "application/xml; charset=utf-8",
        }
    }

    pub fn render(self, title: &str, entries: &[Entry]) -> String {
        match self {
            Self::Yealink => render_yealink(entries),
            Self::Snom => render_snom(title, entries),
            Self::Grandstream => render_grandstream(entries),
            Self::Csv => render_csv(entries),
        }
    }
}

const XML_HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";

fn render_yealink(entries: &[Entry]) -> String {
    let mut out = String::from(XML_HEAD);
    out.push_str("<YealinkIPPhoneDirectory>\n");
    for e in entries {
        out.push_str(&format!(
            "  <DirectoryEntry>\n    <Name>{}</Name>\n    <Telephone>{}</Telephone>\n  </DirectoryEntry>\n",
            xml_escape(&e.name),
            xml_escape(&e.number)
        ));
    }
    out.push_str("</YealinkIPPhoneDirectory>\n");
    out
}

fn render_snom(title: &str, entries: &[Entry]) -> String {
    let mut out = String::from(XML_HEAD);
    out.push_str("<SnomIPPhoneDirectory>\n");
    out.push_str(&format!("  <Title>{}</Title>\n", xml_escape(title)));
    for e in entries {
        out.push_str(&format!(
            "  <DirectoryEntry>\n    <Name>{}</Name>\n    <Telephone>{}</Telephone>\n  </DirectoryEntry>\n",
            xml_escape(&e.name),
            xml_escape(&e.number)
        ));
    }
    out.push_str("</SnomIPPhoneDirectory>\n");
    out
}

fn render_grandstream(entries: &[Entry]) -> String {
    let mut out = String::from(XML_HEAD);
    out.push_str("<AddressBook>\n");
    for e in entries {
        out.push_str(&format!(
            "  <Contact>\n    <FirstName>{}</FirstName>\n    <LastName></LastName>\n    <Phone>\n      <phonenumber>{}</phonenumber>\n      <accountindex>1</accountindex>\n    </Phone>\n  </Contact>\n",
            xml_escape(&e.name),
            xml_escape(&e.number)
        ));
    }
    out.push_str("</AddressBook>\n");
    out
}

fn render_csv(entries: &[Entry]) -> String {
    let mut out = String::from("name,number\r\n");
    for e in entries {
        out.push_str(&csv_field(&defuse_formula(&e.name)));
        out.push(',');
        out.push_str(&csv_field(&e.number));
        out.push_str("\r\n");
    }
    out
}

/// Escape XML text and drop characters XML 1.0 forbids (control chars).
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(' '),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

fn csv_field(s: &str) -> String {
    let clean: String = s.chars().filter(|c| !c.is_control()).collect();
    if clean.contains([',', '"']) {
        format!("\"{}\"", clean.replace('"', "\"\""))
    } else {
        clean
    }
}

/// Keep spreadsheet apps from evaluating a display name as a formula.
fn defuse_formula(s: &str) -> String {
    if s.starts_with(['=', '+', '-', '@']) {
        format!("'{s}")
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<Entry> {
        vec![
            Entry {
                name: "Müller & <Söhne>".into(),
                number: "1001".into(),
            },
            Entry {
                name: "=HYPERLINK(\"x\")".into(),
                number: "+493023125999".into(),
            },
        ]
    }

    #[test]
    fn maps_request_files_to_formats() {
        assert_eq!(Format::from_file("yealink.xml"), Some(Format::Yealink));
        assert_eq!(Format::from_file("Fanvil.XML"), Some(Format::Yealink));
        assert_eq!(Format::from_file("snom.xml"), Some(Format::Snom));
        assert_eq!(
            Format::from_file("grandstream/phonebook.xml"),
            Some(Format::Grandstream)
        );
        assert_eq!(Format::from_file("phonebook.csv"), Some(Format::Csv));
        assert_eq!(Format::from_file("../etc/passwd"), None);
    }

    #[test]
    fn yealink_escapes_names() {
        let xml = Format::Yealink.render("t", &entries());
        assert!(xml.contains("<YealinkIPPhoneDirectory>"));
        assert!(xml.contains("<Name>Müller &amp; &lt;Söhne&gt;</Name>"));
        assert!(xml.contains("<Telephone>1001</Telephone>"));
        assert!(!xml.contains("<Söhne>"));
    }

    #[test]
    fn snom_has_title_and_entries() {
        let xml = Format::Snom.render("Büro", &entries());
        assert!(xml.contains("<SnomIPPhoneDirectory>"));
        assert!(xml.contains("<Title>Büro</Title>"));
        assert_eq!(xml.matches("<DirectoryEntry>").count(), 2);
    }

    #[test]
    fn grandstream_uses_address_book_layout() {
        let xml = Format::Grandstream.render("t", &entries());
        assert!(xml.contains("<AddressBook>"));
        assert!(xml.contains("<phonenumber>+493023125999</phonenumber>"));
        assert!(xml.contains("<accountindex>1</accountindex>"));
    }

    #[test]
    fn csv_quotes_and_defuses_formulas() {
        let csv = Format::Csv.render("t", &entries());
        let lines: Vec<&str> = csv.split("\r\n").collect();
        assert_eq!(lines[0], "name,number");
        assert_eq!(lines[1], "Müller & <Söhne>,1001");
        assert_eq!(lines[2], "\"'=HYPERLINK(\"\"x\"\")\",+493023125999");
    }

    #[test]
    fn xml_escape_drops_control_characters() {
        assert_eq!(xml_escape("a\u{0}b\u{1b}c\td"), "abc d");
    }
}
