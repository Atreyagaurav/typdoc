use chrono::{DateTime, Local, Utc};
use core::num::NonZero;
use iced::Element;
use iced::widget::{
    button, checkbox, column, container, image, mouse_area, operation::focus, pick_list, row,
    scrollable, space::horizontal, text, text::Rich, text_editor, text_input, tooltip,
};
use iced::{Color, Length, Task};
use iced_palace::widget::{ellipsized_text, labeled_slider};
use iced_split::vertical_split;
use indexmap::{IndexMap, map::MutableEntryKey};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::{fs::File, path::Path};
use typst::foundations::{Dict, Value};
use typst::layout::{PageRange, PageRanges};
use typst_as_lib::{TypstEngine, TypstTemplateMainFile, typst_kit_options::TypstKitFontOptions};
use typst_iced_editor::{Action, Content, code_editor};
use typst_layout::PagedDocument;
use zip::ZipWriter;
use zip::read::ZipArchive;
use zip::write::FileOptions;
mod error;
mod icons;
mod viewer;

macro_rules! current_user {
    () => {
        whoami::realname().ok().or_else(|| whoami::username().ok())
    };
}

fn main() {
    iced::application(State::new, State::update, State::view)
        .font(icons::FONT)
        .title("TypDoc - A Typst Based Document Format")
        .run()
        .unwrap()
}

enum EditableVariable {
    VariableName,
    VariableValue,
    ResourceName,
}

struct CurrentlyEditing {
    variable: EditableVariable,
    index: usize,
    value: String,
}

struct State {
    filepath: Option<PathBuf>,
    project: Project,
    engine: Option<TypstEngine<TypstTemplateMainFile>>,
    document: Option<PagedDocument>,
    alternative: Option<String>,
    editing: Option<CurrentlyEditing>,
    page: Result<image::Allocation, error::TypstError>,
    curr_page: usize,
    pix_pt: f64,
    split_at: f32,
    query: Option<Query>,
}

impl Default for State {
    fn default() -> Self {
        State {
            filepath: None,
            project: Project::default(),
            engine: None,
            document: None,
            alternative: None,
            editing: None,
            page: Err(error::TypstError::default()),
            curr_page: 0,
            pix_pt: 2.2,
            split_at: 0.5,
            query: None,
        }
    }
}

impl State {
    fn new() -> (Self, Task<Message>) {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.as_slice() {
            [] => (
                State {
                    pix_pt: 2.2,
                    ..Default::default()
                },
                Task::none(),
            ),
            [path] => {
                let ext = Path::new(path).extension().map(|s| s.to_string_lossy());
                let project = match ext.as_deref() {
                    Some("typdoc") | Some("zip") => {
                        Project::from_typdoc_file(path.as_ref()).unwrap()
                    }
                    Some("typ") => Project::from_typst_file(path.as_ref()).unwrap(),
                    Some(x) => {
                        panic!("Unknown File type: {x}")
                    }
                    _ => {
                        panic!("Unknown File type")
                    }
                };
                let engine = Some(project.typst_engine(project.template.clone()));
                (
                    State {
                        project,
                        engine,
                        pix_pt: 2.2,
                        ..Default::default()
                    },
                    Task::done(Message::RefreshPage),
                )
            }
            [..] => panic!("invalid inputs"),
        }
    }

    fn has_query(&self) -> bool {
        matches!(self.query, Some(_))
    }

    fn non_template_query(&self) -> Option<&Query> {
        match &self.query {
            None | Some(Query::EditTemplate(..)) => None,
            Some(q) => Some(q),
        }
    }

    fn edit_template(&self) -> Option<(&Content, &bool)> {
        match &self.query {
            Some(Query::EditTemplate(c, b)) => Some((c, b)),
            _ => None,
        }
    }

    fn variables(&self) -> &IndexMap<String, Variable> {
        let alt = if let Some(alt) = &self.alternative {
            &self.project.alternatives[alt]
        } else {
            &self.project.variables
        };
        &alt.variables
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct ExportOptions {
    format: ExportFormat,
    // document: String,
    filename: String,
    pages: String,
    export_all: bool,
}

enum TemplatePart<'a> {
    Var(&'a str),
    Lit(&'a str),
    Page(&'a str, usize),
}

/// Template for the names, variables inside {}, page numbers are variables that end in one or more #
/// multiple # are zero padded
fn parse_templ(name: &str) -> Vec<TemplatePart<'_>> {
    let mut parts = vec![];
    let mut pointer = 0usize;
    let mut variable = false;
    for (i, c) in name.char_indices() {
        match c {
            '{' if !variable => {
                variable = true;
                if pointer != i {
                    parts.push(TemplatePart::Lit(&name[pointer..i]));
                }
                pointer = i + 1;
            }
            '}' if variable => {
                variable = false;
                if pointer != i {
                    let var = &name[pointer..i];
                    if var.chars().rev().next() == Some('#') {
                        let pre = var.trim_end_matches('#');
                        parts.push(TemplatePart::Page(
                            &name[pointer..(pointer + pre.len())],
                            var.len() - pre.len(),
                        ));
                    } else {
                        parts.push(TemplatePart::Var(var));
                    }
                }
                pointer = i + 1;
            }
            _ => (),
        }
    }
    parts
}

fn render_templ(
    parts: &[TemplatePart],
    variables: &IndexMap<String, Variable>,
    page: Option<usize>,
) -> String {
    let mut result = String::new();
    for p in parts {
        match p {
            TemplatePart::Lit(l) => result.push_str(l),
            TemplatePart::Var(v) => result.push_str(
                &variables
                    .get(*v)
                    .map(|x| x.value.clone())
                    // maybe give error message if variable not found
                    .unwrap_or(format!("{{{v}}}")),
            ),
            TemplatePart::Page(v, p) => {
                if let Some(num) = page {
                    result.push_str(v);
                    result.push_str(&format!("{:0width$}", num, width = p))
                }
            }
        }
    }
    result
}

fn parse_pages(rng: &str) -> Option<PageRanges> {
    if rng.is_empty() {
        return None;
    }
    Some(PageRanges::new(
        rng.split(",")
            .map(|v| match v.split_once("-") {
                Some((a, b)) => {
                    let a = a.trim().parse::<usize>().unwrap();
                    let b = b.trim().parse::<usize>().unwrap();
                    PageRange::new(NonZero::new(a), NonZero::new(b))
                }
                None => {
                    let a = v.trim().parse::<usize>().unwrap();
                    PageRange::new(NonZero::new(a), NonZero::new(a))
                }
            })
            .collect(),
    ))
}

#[derive(Default, Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
enum ExportFormat {
    #[default]
    Pdf,
    Svg,
    Png,
    // Html,
}

impl ExportFormat {
    fn all() -> &'static [ExportFormat] {
        &[ExportFormat::Pdf, ExportFormat::Svg, ExportFormat::Png]
    }

    fn ext(&self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Svg => "svg",
            Self::Png => "png",
            // Self::Html => "html",
        }
    }

    fn save_doc(
        &self,
        mut templ: Vec<TemplatePart>,
        vars: &IndexMap<String, Variable>,
        doc: &PagedDocument,
        pages: &Option<PageRanges>,
    ) {
        match self {
            // ExportFormat::Html => {
            //     let options = typst_html::HtmlOptions::default();
            //     let pdf = typst_html::html(doc, &options).expect("Could not generate pdf.");
            //     let filename = render_templ(&templ, vars, None);
            //     std::fs::write(Path::new(&filename).with_extension("pdf"), pdf)
            //         .expect("Could not write pdf.");
            // }
            ExportFormat::Pdf => {
                let options = typst_pdf::PdfOptions {
                    page_ranges: pages.clone(),
                    tagged: pages.is_none(),
                    ..Default::default()
                };
                let pdf = typst_pdf::pdf(doc, &options).expect("Could not generate pdf.");
                let filename = render_templ(&templ, vars, None);
                std::fs::write(Path::new(&filename).with_extension(self.ext()), pdf)
                    .expect("Could not write pdf.");
            }
            ExportFormat::Png => {
                if doc.pages().len() > 1
                    && !templ.iter().any(|t| matches!(t, TemplatePart::Page(..)))
                {
                    // if no page part in template, add -###
                    templ.push(TemplatePart::Page("-", 3));
                }
                let opt = typst_render::RenderOptions::default();
                for (i, page) in doc.pages().iter().enumerate() {
                    if let Some(prng) = pages {
                        if !prng.includes_page_index(i) {
                            continue;
                        }
                    }
                    let pixmap = typst_render::render(page, &opt);
                    let filename = render_templ(&templ, vars, Some(i));
                    pixmap
                        .save_png(Path::new(&filename).with_extension(self.ext()))
                        .unwrap();
                }
            }
            ExportFormat::Svg => {
                if doc.pages().len() > 1
                    && !templ.iter().any(|t| matches!(t, TemplatePart::Page(..)))
                {
                    // if no page part in template, add -###
                    templ.push(TemplatePart::Page("-", 3));
                }
                let opt = typst_svg::SvgOptions::default();
                for (i, page) in doc.pages().iter().enumerate() {
                    if let Some(prng) = pages {
                        if !prng.includes_page_index(i) {
                            continue;
                        }
                    }
                    let svg = typst_svg::svg(page, &opt);
                    let filename = render_templ(&templ, vars, Some(i));
                    std::fs::write(Path::new(&filename).with_extension(self.ext()), svg).unwrap();
                }
            }
        }
    }
}

impl std::fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        match self {
            Self::Pdf => write!(f, "PDF"),
            Self::Svg => write!(f, "SVG"),
            Self::Png => write!(f, "PNG"),
        }
    }
}

struct PreviewSettings {
    pix_pt: f64,
}

enum Query {
    NewAlternative(String, Option<String>),
    RenameAlternative(String, String),
    EditTemplate(Content, bool),
    EditDescription(text_editor::Content),
    EditResource(String, text_editor::Content),
    ExportFile(ExportOptions),
    PreviewSettings(PreviewSettings),
    Help,
    Info,
}

impl Query {
    fn view<'a>(&'a self, alts: &'a [String]) -> Element<'a, Message> {
        let (title, q, yesno): (&'static str, Element<_>, bool) = match self {
            Query::NewAlternative(name, from) => (
                "Add a new Alternative",
                row![
                    text_input("Name:", &name).on_input(Message::QueryStringEdit),
                    pick_list(alts, from.as_ref(), Message::QueryDropDownChanged),
                ]
                .width(Length::FillPortion(2))
                .into(),
                true,
            ),
            Query::RenameAlternative(old, name) => (
                "Rename Alternative",
                column![
                    row![
                        text("Old Name:").width(Length::FillPortion(1)),
                        text(old).width(Length::FillPortion(2))
                    ],
                    row![
                        text("New Name:").width(Length::FillPortion(1)),
                        text_input("Name", &name)
                            .on_input(Message::QueryStringEdit)
                            .on_submit(Message::SubmitQuery)
                            .width(Length::FillPortion(2))
                    ]
                ]
                .spacing(20)
                .width(Length::FillPortion(2))
                .into(),
                true,
            ),
            // Edit template goes to left pane, so this is never used
            Query::EditTemplate(_, _) => {
                panic!("This should not be used when editing template")
            }
            Query::EditResource(filename, content) => (
                "Edit Resource",
                column![
                    row![text("Editing: "), text(filename), horizontal()]
                        .spacing(10)
                        .width(Length::FillPortion(2)),
                    text_editor(content)
                        .on_action(Message::TextEditorAction)
                        .height(Length::Fill)
                ]
                .spacing(10)
                .into(),
                true,
            ),
            Query::EditDescription(content) => (
                "Edit Description",
                text_editor(&content)
                    .on_action(Message::TextEditorAction)
                    .height(Length::Fill)
                    .into(),
                true,
            ),
            Query::ExportFile(opt) => (
                "Export File",
                column![
                    row![
                        text("Export Format:").width(Length::FillPortion(1)),
                        pick_list(
                            ExportFormat::all(),
                            Some(&opt.format),
                            Message::ExportFormatChanged
                        )
                        .width(Length::FillPortion(2)),
                    ]
                    .spacing(10)
                    .width(Length::FillPortion(1)),
                    row![
                        text("File Name:").width(Length::FillPortion(1)),
                        text_input("File Name", &opt.filename)
                            .on_input(Message::QueryStringEdit)
                            .width(Length::FillPortion(2)),
                    ]
                    .spacing(10)
                    .width(Length::FillPortion(2)),
                    row![
                        text("Pages:").width(Length::FillPortion(1)),
                        text_input("All Pages", &opt.pages)
                            .on_input(Message::QueryString2Edit)
                            .width(Length::FillPortion(2)),
                    ]
                    .spacing(10)
                    .width(Length::FillPortion(2)),
                    row![
                        checkbox(opt.export_all)
                            .label("Export All Alternatives")
                            .on_toggle(Message::QueryCheckboxToggle)
                            .width(Length::FillPortion(2)),
                    ]
                    .spacing(10)
                    .width(Length::FillPortion(2))
                ]
                .width(Length::FillPortion(2))
                .spacing(10)
                .into(),
                true,
            ),
            Query::PreviewSettings(settings) => (
                "Preview Settings",
                row![labeled_slider(
                    "Pixel per Point",
                    (0.1..=20.0, 0.1),
                    settings.pix_pt,
                    Message::QueryPixPtChange,
                    |a| format!("{:.1}", a)
                ),]
                .spacing(20)
                .width(Length::FillPortion(2))
                .into(),
                true,
            ),
            Query::Help => ("Help", column![
		text("TypDoc is a Typst based document format, the document consists of a template (written in typst) with system variables that can be changed from the GUI. User can have multiple alternatives with different variables that can be edited separately. The document alternatives can be exported to PNGs, SVGs, and PDFs."),
		// TODO: add info about variables, how to use them in template, alternatives, exports, PDF preview, etc
		text("Typst is a markup language, similar to Markdown, \"designed to be as powerful as LaTeX while being much easier to learn and use.\" Its compiler is incremental and function calls are memoized for quick update of the document preview."),
		text("Please refer to the typst website (https://typst.app/) for more details on typst and online manual. A PDF manual for typst 0.15.1 is distributed with this application."),
	    ].spacing(10).into(), false),
            Query::Info => (
                "TypDoc - Typst Based Document Format",
                row![text("help")].into(),
                false,
            ),
        };
        let resolve_btns = if yesno {
            row![
                button("Submit").on_press(Message::SubmitQuery),
                horizontal(),
                button("Cancel").on_press(Message::CancelQuery)
            ]
            .spacing(25)
        } else {
            row![
                horizontal(),
                button("Close").on_press(Message::CancelQuery),
                horizontal()
            ]
        };
        column![text(title), q, resolve_btns]
            .spacing(10)
            .padding(30)
            .into()
    }
}

#[derive(Clone)]
enum Message {
    OpenProject,
    OpenFile(Option<PathBuf>),
    SaveProject,
    SaveAsProject,
    SaveAsFile(Option<PathBuf>),
    RefreshPage,
    SubmitQuery,
    CancelQuery,
    OpenHelp,
    OpenInfo,
    EditTemplate,
    PreviewSettings,
    TemplateEditorAction(Action),
    TextEditorAction(text_editor::Action),
    QueryStringEdit(String),
    QueryString2Edit(String),
    QueryDropDownChanged(String),
    ResourceTypeChanged(usize, ResourceType),
    QueryCheckboxToggle(bool),
    QueryPixPtChange(f64),
    ExportFormatChanged(ExportFormat),
    ProjectNameChange(String),
    ProjectDescriptionChange(String),
    MultiLineDescription,
    ShowDefault,
    NewAlternative,
    RenameAlternative,
    AlternativeSelect(String),
    StartEdit(usize, bool),
    EditVariableField(String),
    SubmitVariableEdit,
    NewVariable,
    StartExport,
    EditResource(usize),
    RenameResource(usize),
    DeleteResource(usize),
    DownloadResource(usize),
    DownloadResourceTo(usize, Option<PathBuf>),
    UploadResource,
    UploadFiles(Option<Vec<PathBuf>>),
    CSVExportStart,
    CSVImportStart,
    CSVExport(Option<PathBuf>),
    CSVImport(Option<PathBuf>),
    NextPage,
    PreviousPage,
    PageChange(String),
    SplitMoved(f32),
    Allocated(Result<image::Allocation, image::Error>),
}

struct TypDoc;

impl State {
    fn name() -> &'static str {
        "TypDoc"
    }

    fn boot(&self) -> (State, Task<Message>) {
        State::new()
    }

    fn finish_editing(&mut self) -> bool {
        if let Some(editing) = self.editing.take() {
            match &editing.variable {
                EditableVariable::VariableName => {
                    // change name; if defaults rename the variable in all alternatives
                    // TODO: it should only happen when we're on defaults
                    let val = editing.value.trim();

                    if let Some(alt) = &self.alternative {
                        if !self.project.alternatives[alt].set_name(editing.index, val) {
                            false
                        } else {
                            self.editing = Some(editing);
                            true
                        }
                    } else {
                        let old = self
                            .project
                            .variables
                            .variables
                            .get_index(editing.index)
                            .map(|(k, _)| k.to_string())
                            .unwrap_or_default();
                        if !self.project.variables.set_name(editing.index, val) {
                            self.editing = Some(editing);
                            return false;
                        }
                        for alt in self.project.alternatives.values_mut() {
                            alt.rename(&old, val);
                        }
                        true
                    }
                }
                EditableVariable::VariableValue => {
                    // change value; simply replace the value
                    let alt = if let Some(alt) = &self.alternative {
                        &mut self.project.alternatives[alt]
                    } else {
                        &mut self.project.variables
                    };
                    if let Some((_, v)) = alt.variables.get_index_mut(editing.index) {
                        if v.value != editing.value {
                            v.value = editing.value;
                            v.last_modified = Utc::now();
                            v.modified_by = current_user!();
                        }
                        true
                    } else {
                        true
                    }
                }
                EditableVariable::ResourceName => {
                    if self
                        .project
                        .resources
                        .replace_index(editing.index, editing.value.to_string())
                        .is_ok()
                    {
                        if let Some((_, v)) = self.project.resources.get_index_mut(editing.index) {
                            if v.path != editing.value {
                                v.path = PathBuf::from(editing.value);
                                v.last_modified = Utc::now();
                                self.engine = None;
                                self.document = None;
                            }
                            true
                        } else {
                            true
                        }
                    } else {
                        false
                    }
                }
            }
        } else {
            true
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::OpenProject => {
                return Task::perform(open_file_dialog(), Message::OpenFile);
            }
            Message::OpenFile(Some(path)) => {
                self.project = Project::from_typdoc_file(&path).unwrap();
                self.filepath = Some(path);
                self.query = None;
                self.editing = None;
                self.engine = None;
                self.document = None;
                return Task::done(Message::RefreshPage);
            }
            Message::SaveProject => {
                if let Some((cont, _)) = self.edit_template() {
                    self.project.template = cont.text();
                }
                if let Some(path) = &self.filepath {
                    self.project.save_file(path).unwrap();
                } else {
                    return Task::done(Message::SaveAsProject);
                }
            }
            Message::SaveAsProject => {
                return Task::perform(
                    save_file_dialog("document.typdoc".into()),
                    Message::SaveAsFile,
                );
            }
            Message::SaveAsFile(Some(path)) => {
                self.project.save_file(&path).unwrap();
                self.filepath = Some(path);
            }
            Message::CSVExportStart => {
                return Task::perform(save_file_dialog("variables.csv".into()), Message::CSVExport);
            }
            Message::CSVImportStart => {
                return Task::perform(csv_import_dialog(), Message::CSVImport);
            }
            Message::CSVExport(Some(fname)) => {
                self.project.export_csv(fname);
            }
            Message::CSVImport(Some(fname)) => {
                self.project.import_csv(fname);
            }
            Message::UploadResource => {
                return Task::perform(upload_files_dialog(), Message::UploadFiles);
            }
            Message::DownloadResource(ind) => {
                if let Some((f, _)) = self.project.resources.get_index(ind) {
                    return Task::perform(save_file_dialog(f.to_string()), move |p| {
                        Message::DownloadResourceTo(ind, p)
                    });
                }
            }
            Message::DownloadResourceTo(ind, Some(path)) => {
                std::fs::write(
                    path,
                    &self.project.resources.get_index(ind).unwrap().1.contents,
                )
                .unwrap();
            }
            Message::DeleteResource(ind) => {
                _ = self.project.resources.shift_remove_index(ind);
            }
            Message::UploadFiles(None) => (),
            Message::UploadFiles(Some(filenames)) => {
                for fname in filenames {
                    self.project.add_resource(fname);
                }
                self.engine
                    .replace(self.project.typst_engine(self.project.template.clone()));
            }
            Message::RefreshPage => {
                let alt = if let Some(alt) = &self.alternative {
                    &self.project.alternatives[alt]
                } else {
                    &self.project.variables
                };
                let vars: Dict = alt
                    .variables
                    .iter()
                    .map(|(k, v)| (k.as_str().into(), Value::Str(v.value.clone().into())))
                    .collect();

                let output = if let Some((cont, _)) = self.edit_template() {
                    let eng = self.project.typst_engine(cont.text());
                    error::compile_typst(&eng, vars)
                } else {
                    let eng = self.engine.get_or_insert_with(|| {
                        self.project.typst_engine(self.project.template.clone())
                    });
                    error::compile_typst(eng, vars)
                };

                self.document = match output {
                    Ok(s) => Some(s),
                    Err(e) => {
                        self.page = Err(e);
                        None
                    }
                };
                if let Some(doc) = &self.document {
                    let opt = typst_render::RenderOptions {
                        pixel_per_pt: self.pix_pt.into(),
                        ..Default::default()
                    };
                    let page = match doc.pages().get(self.curr_page) {
                        Some(p) => &p,
                        None => {
                            self.curr_page = 0;
                            &doc.pages()[0]
                        }
                    };
                    let pixmap = typst_render::render(page, &opt);
                    return image::allocate(image::Handle::from_rgba(
                        pixmap.width(),
                        pixmap.height(),
                        pixmap.data().to_vec(),
                    ))
                    .map(Message::Allocated);
                }
            }
            Message::PageChange(new) => {
                if let Some(d) = &self.document {
                    if let Ok(p) = new.parse::<usize>() {
                        let opt = typst_render::RenderOptions::default();
                        match d.pages().get(p - 1) {
                            Some(page) => {
                                self.curr_page = p - 1;
                                let pixmap = typst_render::render(page, &opt);
                                return image::allocate(image::Handle::from_rgba(
                                    pixmap.width(),
                                    pixmap.height(),
                                    pixmap.data().to_vec(),
                                ))
                                .map(Message::Allocated);
                            }
                            None => (),
                        }
                        return Task::none();
                    }
                }
            }
            Message::NextPage => {
                if let Some(d) = &self.document {
                    let opt = typst_render::RenderOptions::default();
                    match d.pages().get(self.curr_page + 1) {
                        Some(page) => {
                            self.curr_page += 1;
                            let pixmap = typst_render::render(page, &opt);
                            return image::allocate(image::Handle::from_rgba(
                                pixmap.width(),
                                pixmap.height(),
                                pixmap.data().to_vec(),
                            ))
                            .map(Message::Allocated);
                        }
                        None => return Task::none(),
                    }
                }
            }
            Message::PreviousPage => {
                if self.curr_page > 0
                    && let Some(d) = &self.document
                {
                    let opt = typst_render::RenderOptions::default();
                    match d.pages().get(self.curr_page - 1) {
                        Some(page) => {
                            self.curr_page -= 1;
                            let pixmap = typst_render::render(page, &opt);
                            return image::allocate(image::Handle::from_rgba(
                                pixmap.width(),
                                pixmap.height(),
                                pixmap.data().to_vec(),
                            ))
                            .map(Message::Allocated);
                        }
                        None => return Task::none(),
                    }
                }
            }
            Message::SubmitQuery => {
                let q = match self.query.take() {
                    Some(q) => q,
                    // invalid state
                    None => return Task::none(),
                };
                match q {
                    Query::NewAlternative(name, from) => {
                        self.project.add_alternative(name.clone(), from);
                        self.alternative = Some(name)
                    }
                    Query::RenameAlternative(old, name) => {
                        self.project.rename_alternative(&old, name.clone());
                        self.alternative = Some(name)
                    }
                    Query::EditTemplate(content, _) => {
                        self.project.template = content.text();
                        self.engine =
                            Some(self.project.typst_engine(self.project.template.clone()));
                    }
                    Query::EditDescription(content) => {
                        self.project.metadata.description = content.text();
                    }
                    Query::EditResource(filename, content) => {
                        self.project.resources[&filename]
                            .update(content.text().as_bytes().to_vec());
                    }
                    Query::ExportFile(opt) => {
                        let pages = parse_pages(opt.pages.trim());
                        if opt.export_all {
                            let variables =
                                self.project.alternatives.values().map(|a| &a.variables);
                            for alt_vars in variables {
                                let vars: Dict = alt_vars
                                    .iter()
                                    .map(|(k, v)| {
                                        (k.as_str().into(), Value::Str(v.value.clone().into()))
                                    })
                                    .collect();

                                let eng = self.engine.get_or_insert_with(|| {
                                    self.project.typst_engine(self.project.template.clone())
                                });
                                match eng.compile_with_input(vars).output {
                                    Ok(doc) => {
                                        let templ = parse_templ(&opt.filename);
                                        opt.format.save_doc(templ, alt_vars, &doc, &pages);
                                    }
                                    Err(e) => {
                                        eprintln!("Error compiling: {e:?}");
                                        break;
                                    }
                                };
                            }
                        } else {
                            if let Some(d) = &self.document {
                                let templ = parse_templ(&opt.filename);
                                opt.format.save_doc(templ, self.variables(), d, &pages);
                            }
                        }
                        // update this for next time; doing it this
                        // way so that cancelled Query doesn't
                        // overwrite the export options in the project
                        self.project.export_options = Some(opt);
                    }
                    Query::PreviewSettings(set) => {
                        self.pix_pt = set.pix_pt;
                    }
                    Query::Help | Query::Info => return Task::none(),
                };
                return Task::done(Message::RefreshPage);
            }
            Message::CancelQuery => {
                let update = self.edit_template().is_some();
                self.query = None;
                if update {
                    // because we show the page based on the
                    // upsubmitted template content, we want to
                    // refresh it
                    return Task::done(Message::RefreshPage);
                }
            }
            Message::QueryDropDownChanged(v) => {
                if let Some(Query::NewAlternative(_, from)) = &mut self.query {
                    *from = Some(v);
                }
            }
            Message::QueryStringEdit(val) => {
                match self.query.take() {
                    Some(Query::NewAlternative(_, from)) => {
                        self.query = Some(Query::NewAlternative(val, from));
                    }
                    Some(Query::RenameAlternative(old, _)) => {
                        self.query = Some(Query::RenameAlternative(old, val));
                    }
                    Some(Query::ExportFile(mut opt)) => {
                        opt.filename = val;
                        self.query = Some(Query::ExportFile(opt));
                    }
                    q => {
                        self.query = q;
                    }
                };
            }
            Message::ExportFormatChanged(val) => {
                match self.query.take() {
                    Some(Query::ExportFile(mut opt)) => {
                        opt.format = val;
                        self.query = Some(Query::ExportFile(opt));
                    }
                    q => {
                        self.query = q;
                    }
                };
            }
            Message::QueryString2Edit(val) => {
                match self.query.take() {
                    Some(Query::ExportFile(mut opt)) => {
                        opt.pages = val;
                        self.query = Some(Query::ExportFile(opt));
                    }
                    q => {
                        self.query = q;
                    }
                };
            }
            Message::QueryPixPtChange(val) => {
                match self.query.take() {
                    Some(Query::PreviewSettings(mut set)) => {
                        set.pix_pt = val;
                        self.query = Some(Query::PreviewSettings(set));
                    }
                    q => {
                        self.query = q;
                    }
                };
            }
            Message::QueryCheckboxToggle(val) => {
                match self.query.take() {
                    Some(Query::ExportFile(mut opt)) => {
                        opt.export_all = val;
                        self.query = Some(Query::ExportFile(opt));
                    }
                    Some(Query::EditTemplate(cont, _)) => {
                        self.query = Some(Query::EditTemplate(cont, val));
                    }
                    q => {
                        self.query = q;
                    }
                };
            }
            Message::TemplateEditorAction(act) => {
                match &mut self.query {
                    Some(Query::EditTemplate(content, update)) => {
                        let update = *update && act.is_edit();
                        content.perform(act);
                        if update {
                            return Task::done(Message::RefreshPage);
                        }
                    }
                    _ => (),
                };
            }
            Message::TextEditorAction(act) => {
                match &mut self.query {
                    Some(Query::EditDescription(content)) => {
                        content.perform(act);
                    }
                    Some(Query::EditResource(_, content)) => {
                        content.perform(act);
                    }
                    _ => (),
                };
            }
            Message::ProjectNameChange(name) => {
                self.project.metadata.name = name;
            }
            Message::ProjectDescriptionChange(desc) => {
                self.project.metadata.description = desc;
            }
            Message::ShowDefault => {
                self.alternative = None;
                return Task::done(Message::RefreshPage);
            }
            Message::NewAlternative => {
                self.query = Some(Query::NewAlternative(
                    String::new(),
                    self.alternative.clone(),
                ));
            }
            Message::RenameAlternative => {
                if let Some(alt) = &self.alternative {
                    self.query = Some(Query::RenameAlternative(alt.to_string(), alt.to_string()));
                }
            }
            Message::OpenHelp => {
                self.query = Some(Query::Help);
            }
            Message::OpenInfo => {
                self.query = Some(Query::Info);
            }
            Message::PreviewSettings => {
                self.query = Some(Query::PreviewSettings(PreviewSettings {
                    pix_pt: self.pix_pt,
                }));
            }
            Message::StartExport => {
                let opt = self
                    .project
                    .export_options
                    .clone()
                    .unwrap_or_else(|| ExportOptions {
                        filename: "document{-##}".into(),
                        ..Default::default()
                    });
                self.query = Some(Query::ExportFile(opt));
            }
            Message::MultiLineDescription => {
                self.query = Some(Query::EditDescription(text_editor::Content::with_text(
                    &self.project.metadata.description,
                )));
            }
            Message::EditTemplate => {
                self.query = Some(Query::EditTemplate(
                    Content::with_text(&self.project.template),
                    true,
                ));
            }
            Message::EditResource(ind) => {
                if let Some((name, res)) = self.project.resources.get_index(ind) {
                    if let Ok(cont) = str::from_utf8(&res.contents) {
                        self.query = Some(Query::EditResource(
                            name.to_string(),
                            text_editor::Content::with_text(cont),
                        ));
                    } else {
                        // invalid string, we need to add error display system
                    }
                }
            }
            Message::AlternativeSelect(alt) => {
                if self.finish_editing() {
                    self.alternative = Some(alt);
                    return Task::done(Message::RefreshPage);
                }
            }
            Message::ResourceTypeChanged(ind, rt) => {
                if let Some((_, res)) = self.project.resources.get_index_mut(ind) {
                    res.ty = Some(rt);
                }
            }
            Message::EditVariableField(fd) => {
                if let Some(var) = &mut self.editing {
                    var.value = fd;
                }
            }
            Message::SubmitVariableEdit => {
                if self.finish_editing() {
                    return Task::done(Message::RefreshPage);
                }
            }
            Message::NewVariable => {
                self.finish_editing();
                if self.editing.is_none() {
                    self.editing = Some(CurrentlyEditing {
                        variable: EditableVariable::VariableName,
                        index: self.project.variables.variables.len(),
                        value: String::new(),
                    });
                    self.project
                        .variables
                        .variables
                        .insert(String::new(), Variable::default());

                    for alt in self.project.alternatives.values_mut() {
                        alt.variables.insert(String::new(), Variable::default());
                    }
                    return focus("currentEdit");
                }
            }
            Message::RenameResource(ind) => {
                self.finish_editing();
                if self.editing.is_none() {
                    self.editing = Some(CurrentlyEditing {
                        variable: EditableVariable::ResourceName,
                        index: ind,
                        value: self
                            .project
                            .resources
                            .get_index(ind)
                            .map(|(r, _)| r.to_string())
                            .unwrap_or_default(),
                    });
                    return focus("currentEdit");
                }
            }
            Message::StartEdit(ind, key) => {
                self.finish_editing();
                if self.editing.is_none() {
                    let alt = if let Some(alt) = &self.alternative {
                        &self.project.alternatives[alt]
                    } else {
                        &self.project.variables
                    };
                    if let Some((k, v)) = alt.variables.get_index(ind) {
                        let val = if key {
                            k.to_string()
                        } else {
                            v.value.to_string()
                        };
                        self.editing = Some(CurrentlyEditing {
                            variable: if key {
                                EditableVariable::VariableName
                            } else {
                                EditableVariable::VariableValue
                            },
                            index: ind,
                            value: val,
                        });
                        return focus("currentEdit");
                    }
                }
            }
            Message::SplitMoved(f) => {
                self.split_at = f;
            }
            Message::Allocated(Ok(img)) => self.page = Ok(img),
            _ => (),
        }
        Task::none()
    }

    fn view<'a>(&'a self) -> Element<'a, Message> {
        column![
            vertical_split(
                self.left_pane(),
                self.right_pane(),
                self.split_at,
                Message::SplitMoved,
            ),
            row![
                tooltip(
                    mouse_area(text("TypDoc v1.0 (typst 0.15.1)")).on_press(Message::OpenInfo),
                    "Click for more information about the program",
                    tooltip::Position::Top
                )
                .style(container::rounded_box),
                horizontal(),
                text("© 2026 Gaurav Atreya")
            ]
            .padding(5)
        ]
        .into()
    }

    fn left_pane<'a>(&'a self) -> Element<'a, Message> {
        if let Some((content, update)) = self.edit_template() {
            column![
                text("Edit Typst Template"),
                row![
                    button("Submit").on_press(Message::SubmitQuery),
                    icons::action(
                        icons::download_icon(),
                        "Save Project",
                        Some(Message::SaveProject)
                    ),
                    horizontal(),
                    checkbox(*update).on_toggle(Message::QueryCheckboxToggle),
                    text("Instant Update"),
                    horizontal(),
                    button("Cancel").on_press(Message::CancelQuery)
                ]
                .spacing(5),
                code_editor(&content)
                    .on_action(Message::TemplateEditorAction)
                    .height(Length::Fill)
                    .width(Length::FillPortion(4)),
            ]
            .width(Length::FillPortion(2))
            .spacing(10)
            .padding(30)
            .into()
        } else {
            let resources = self
                .project
                .resources
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    let name: Element<_> = match &self.editing {
                        Some(CurrentlyEditing {
                            variable: EditableVariable::ResourceName,
                            index,
                            value,
                        }) if index == &i => text_input("Name", value)
                            .id("currentEdit")
                            .on_input(Message::EditVariableField)
                            .on_submit(Message::SubmitVariableEdit)
                            .width(Length::FillPortion(2))
                            .into(),
                        _ => mouse_area(
                            container(ellipsized_text(k))
                                .padding(5)
                                .style(container::bordered_box)
                                .width(Length::FillPortion(2)),
                        )
                        .on_press(Message::RenameResource(i))
                        .into(),
                    };
                    row![
                        icons::action(
                            icons::download_icon(),
                            "Download",
                            Some(Message::DownloadResource(i))
                        ),
                        icons::action(
                            icons::pencil_icon(),
                            "Edit",
                            (v.valid_text && self.query.is_none())
                                .then(|| Message::EditResource(i))
                        ),
                        pick_list(ResourceType::all(), v.ty.clone(), move |t| {
                            Message::ResourceTypeChanged(i, t)
                        })
                        .placeholder("Type"),
                        name,
                        tooltip(
                            container(ellipsized_text(v.relative_time()))
                                .padding(5)
                                .style(container::bordered_box)
                                .width(Length::FillPortion(1)),
                            container(text(v.modified_by())).style(container::rounded_box),
                            tooltip::Position::Top,
                        ),
                        horizontal().width(10),
                        icons::danger_action(
                            icons::trash_icon(),
                            "Delete",
                            Some(Message::DeleteResource(i))
                        ),
                    ]
                    .spacing(10)
                    .into()
                })
                .collect();

            column![
                row![
                    icons::action(
                        icons::open_icon(),
                        "Open Project",
                        Some(Message::OpenProject)
                    ),
                    icons::action(icons::help_icon(), "Open Help", Some(Message::OpenHelp)),
                    horizontal(),
                    icons::action(
                        icons::download_icon(),
                        "Save Project",
                        Some(Message::SaveProject)
                    ),
                    icons::action(
                        icons::add_new_icon(),
                        "Save As New Project",
                        Some(Message::SaveAsProject)
                    ),
                ]
                .spacing(5),
                row![
                    ellipsized_text("Project Name:").width(Length::FillPortion(1)),
                    text_input("Name", &self.project.metadata.name)
                        .on_input(Message::ProjectNameChange)
                        .width(Length::FillPortion(3))
                ]
                .width(Length::Fill),
                row![
                    ellipsized_text("Description:").width(Length::FillPortion(1)),
                    if self.project.metadata.description.contains("\n") {
                        row![
                            tooltip(
                                text_input(
                                    "Description",
                                    &self
                                        .project
                                        .metadata
                                        .description
                                        .split("\n")
                                        .next()
                                        .unwrap_or("")
                                )
                                .width(Length::Fill),
                                container(text(&self.project.metadata.description).width(300))
                                    .style(container::rounded_box)
                                    .padding(10),
                                tooltip::Position::Top,
                            ),
                            icons::action(
                                icons::pencil_icon(),
                                "Edit Description",
                                self.query.is_none().then(|| Message::MultiLineDescription)
                            ),
                        ]
                        .width(Length::FillPortion(3))
                    } else {
                        row![
                            text_input("Description", &self.project.metadata.description)
                                .width(Length::Fill)
                                .on_input(Message::ProjectDescriptionChange),
                            icons::action(
                                icons::pencil_icon(),
                                "Edit Description",
                                self.query.is_none().then(|| Message::MultiLineDescription)
                            ),
                        ]
                        .width(Length::FillPortion(3))
                    }
                ],
                row![
                    ellipsized_text("Alternative:").width(Length::FillPortion(1)),
                    row![
                        pick_list(
                            self.project.alt_list.as_ref(),
                            self.alternative.as_ref(),
                            Message::AlternativeSelect
                        )
                        .placeholder("Default")
                        .width(Length::Fill),
                        icons::action(
                            icons::pencil_icon(),
                            "Edit Alternative",
                            (self.alternative.is_some() && self.query.is_none())
                                .then(|| Message::RenameAlternative)
                        ),
                        icons::action(
                            icons::add_new_icon(),
                            "Add New Alternative",
                            self.query.is_none().then(|| Message::NewAlternative)
                        ),
                    ]
                    .width(Length::FillPortion(3)),
                ]
                .width(Length::Fill),
                row![
                    ellipsized_text("Variables"),
                    icons::action(
                        icons::double_up_icon(),
                        "Export Alternatives as CSV",
                        self.query.is_none().then(|| Message::CSVExportStart)
                    ),
                    horizontal().width(Length::Fill),
                    icons::action(
                        icons::double_down_icon(),
                        "Load Alternatives from CSV",
                        self.query.is_none().then(|| Message::CSVImportStart)
                    )
                ]
                .spacing(5),
                container(
                    scrollable(match &self.alternative {
                        Some(alt) => self.project.alternatives[alt].view(&self.editing, false),
                        None => self.project.variables.view(&self.editing, true),
                    })
                    .height(Length::FillPortion(1))
                )
                .style(container::bordered_box)
                .padding(5),
                row![
                    text("Resources"),
                    horizontal().width(Length::Fill),
                    icons::action(
                        icons::upload_icon(),
                        "Upload Resources",
                        self.query.is_none().then(|| Message::UploadResource)
                    ),
                ],
                container(
                    scrollable(
                        iced::widget::Column::from_vec(resources)
                            .spacing(10)
                            .width(Length::Fill)
                    )
                    .height(Length::FillPortion(1))
                )
                .style(container::bordered_box)
                .padding(5),
                row![
                    button("Show Defaults").on_press(Message::ShowDefault),
                    horizontal().width(Length::Fill),
                    button("Edit Template")
                        .on_press_maybe(self.query.is_none().then(|| Message::EditTemplate)),
                ]
            ]
            .padding(10)
            .spacing(10)
            .width(Length::FillPortion(2))
            .into()
        }
    }

    fn right_pane<'a>(&'a self) -> Element<'a, Message> {
        if let Some(query) = self.non_template_query() {
            query.view(&self.project.alt_list)
        } else {
            column![
                row![
                    icons::action(
                        icons::refresh_icon(),
                        "Refresh Page",
                        Some(Message::RefreshPage)
                    ),
                    icons::action(
                        icons::cog_icon(),
                        "Preview Settings",
                        (!self.has_query()).then_some(Message::PreviewSettings)
                    ),
                    horizontal().width(Length::Fill),
                    row![
                        icons::action(
                            icons::left_icon(),
                            "Previous Page",
                            Some(Message::PreviousPage)
                        ),
                        text_input::TextInput::new("P", &format!("{}", self.curr_page + 1))
                            .on_input(Message::PageChange)
                            .width(50),
                        text("/"),
                        text(self.document.as_ref().map(|d| d.pages().len()).unwrap_or(1)),
                        icons::action(icons::right_icon(), "Next Page", Some(Message::NextPage)),
                    ]
                    .spacing(25)
                    .height(25),
                    horizontal().width(Length::FillPortion(1)),
                    icons::action(
                        icons::file_pdf_icon(),
                        "Export",
                        (!self.has_query()).then_some(Message::StartExport)
                    ),
                ]
                .spacing(5),
                self.page()
            ]
            .padding(10)
            .spacing(25)
            .width(Length::FillPortion(2))
            .into()
        }
    }

    fn page<'a>(&'a self) -> Element<'a, Message> {
        match &self.page {
            Ok(p) => viewer::Viewer::new(p.handle())
                .content_fit(iced::ContentFit::Contain)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            Err(e) => Rich::with_spans(&e.errors)
                .font(iced::font::Font::MONOSPACE)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
        }
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Project {
    metadata: Metadata,
    #[serde(skip)]
    template: String,
    template_info: TemplateInfo,
    variables: Alternative,
    resources: IndexMap<String, Resource>,
    alternatives: IndexMap<String, Alternative>,
    export_options: Option<ExportOptions>,
    // redundancy for the pick_list
    alt_list: Vec<String>,
}

impl Project {
    fn add_alternative(&mut self, name: String, from: Option<String>) {
        if self.alternatives.contains_key(&name) {
            return;
        }

        let mut old = match from {
            Some(f) => self.alternatives[&f].clone(),
            None => self.variables.clone(),
        };
        old.name = name.clone();
        self.alternatives.insert(name.clone(), old);
        self.alt_list.push(name);
    }

    fn rename_alternative(&mut self, old: &str, name: String) -> bool {
        if self.alternatives.contains_key(&name) {
            return false;
        }
        if let Some(index) = self.alternatives.get_index_of(old) {
            if self
                .alternatives
                .replace_index(index, name.clone())
                .is_err()
            {
                return false;
            }
            match self.alternatives.get_index_entry(index) {
                Some(mut f) => {
                    *f.key_mut() = name.clone();
                    self.alt_list[index] = name;
                    true
                }
                None => false,
            }
        } else {
            false
        }
    }

    fn add_resource(&mut self, filename: PathBuf) {
        let fname = filename.file_name().unwrap().to_string_lossy().to_string();
        let mut file = std::fs::File::open(&filename).unwrap();
        let mut data: Vec<u8> = Vec::new();
        file.read_to_end(&mut data).unwrap();
        self.resources.insert(fname, Resource::new(filename, data));
    }

    fn save_file(&self, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let file = File::create(path)?;
        let mut zip = ZipWriter::new(file);

        zip.start_file("config.json", FileOptions::<()>::default())?;
        let json_config = serde_json::to_string(&self)?;
        zip.write_all(json_config.as_bytes())?;

        zip.start_file("template.typ", FileOptions::<()>::default())?;
        zip.write_all(self.template.as_bytes())?;

        for (name, res) in &self.resources {
            zip.start_file(name, FileOptions::<()>::default())?;
            zip.write_all(&res.contents)?;
        }

        zip.finish()?;
        Ok(())
    }

    fn from_typst_file(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let contents = std::fs::read_to_string(path)?;
        let mut project = Project::default();
        project.template = contents;
        Ok(project)
    }

    fn from_typdoc_file(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let mut archive = ZipArchive::new(file)?;

        let mut project: Project = {
            let mut file = archive.by_name("config.json")?;
            let mut buffer = Vec::new();
            file.read_to_end(&mut buffer)?;
            let contents = String::from_utf8(buffer)?;
            serde_json::from_str(&contents)?
        };
        project.template = {
            let mut file = archive.by_name("template.typ")?;
            let mut buffer = Vec::new();
            file.read_to_end(&mut buffer)?;
            String::from_utf8(buffer)?
        };

        for (name, res) in &mut project.resources {
            let mut file = archive.by_name(name)?;
            let mut buffer = Vec::new();
            file.read_to_end(&mut buffer)?;
            res.contents = buffer.clone();
        }

        Ok(project)
    }

    fn typst_engine(&self, text: String) -> TypstEngine<TypstTemplateMainFile> {
        let res: Vec<(&str, &[u8])> = self
            .resources
            .iter()
            .map(|(k, v)| (k.as_str(), v.contents.as_slice()))
            .collect();
        TypstEngine::builder()
            .with_static_file_resolver(res)
            .main_file(text)
            .search_fonts_with(
                TypstKitFontOptions::default()
                    .include_system_fonts(false)
                    // This line is not necessary, because thats the default.
                    .include_embedded_fonts(true),
            )
            // might as well let users upload fonts; in case someone wants to be fancy
            .fonts(
                self.resources
                    .values()
                    .filter(|r| matches!(r.ty, Some(ResourceType::Font)))
                    .map(|r| r.contents.as_slice()),
            )
            .with_package_file_resolver()
            .build()
    }

    // export alternatives as CSV with values
    fn export_csv(&self, filename: PathBuf) {
        let mut w = csv::Writer::from_path(filename).unwrap();
        let mut fields: Vec<String> = self.variables.variables.keys().cloned().collect();
        fields.insert(0, "".into());
        _ = w.write_record(&fields);
        fn write_vals(w: &mut csv::Writer<File>, vals: &IndexMap<String, Variable>, name: &str) {
            let mut fields: Vec<String> = vals.values().map(|v| v.value.clone()).collect();
            fields.insert(0, name.to_string());
            _ = w.write_record(fields);
        }

        write_vals(&mut w, &self.variables.variables, "");
        for (name, alt) in &self.alternatives {
            write_vals(&mut w, &alt.variables, name);
        }
    }

    // import alternatives from CSV with each row as alternative
    // We need to have an import Query that takes the column with name for alternative, can have template, we use the same system, but have each column available as variables
    fn import_csv(&mut self, filename: PathBuf) {
        let mut rdr = csv::Reader::from_path(filename).unwrap();
        if let Ok(headers) = rdr.headers() {
            let fields: Vec<String> = headers.deserialize(None).unwrap();
            self.alternatives.clear();
            self.alt_list.clear();
            for result in rdr.records() {
                let record = result.unwrap();
                let row: Vec<String> = record.deserialize(None).unwrap();
                let name = row[0].trim().to_string();
                let variables: IndexMap<String, Variable> = fields
                    .iter()
                    .zip(row.into_iter())
                    .skip(if fields[0].is_empty() { 1 } else { 0 })
                    .map(|(k, v)| (k.to_string(), Variable::new(k.to_string(), v)))
                    .collect();
                let alt = Alternative {
                    name: name.clone(),
                    variables,
                };
                if name.is_empty() || name == "Default" {
                    self.variables = alt;
                } else {
                    self.alternatives.insert(name.clone(), alt);
                    self.alt_list.push(name);
                }
            }
        }
    }
}

// use this to put icons, let user edit source and Text files through
// query, add more fonts to typst document, maybe show image previews,
// we can auto detect them but also give a dropdown for user; open using external app by saving to temp dir is also possible...
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
enum ResourceType {
    Image,
    Text,
    Font,
}

impl std::fmt::Display for ResourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Image => "Image",
                Self::Text => "Text",
                Self::Font => "Font",
            }
        )
    }
}

impl ResourceType {
    fn all() -> &'static [Self] {
        &[Self::Image, Self::Text, Self::Font]
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Resource {
    ty: Option<ResourceType>,
    path: PathBuf,
    #[serde(skip)]
    contents: Vec<u8>,
    last_modified: DateTime<Utc>,
    uploaded_by: Option<String>,
    #[serde(default)]
    valid_text: bool,
}

impl Resource {
    fn new(filename: PathBuf, contents: Vec<u8>) -> Self {
        let valid_text = str::from_utf8(&contents).is_ok();
        Resource {
            ty: None,
            path: filename,
            contents: contents,
            last_modified: Utc::now(),
            uploaded_by: current_user!(),
            valid_text,
        }
    }

    fn update(&mut self, contents: Vec<u8>) {
        self.valid_text = str::from_utf8(&contents).is_ok();
        self.contents = contents;
        self.last_modified = Utc::now();
        self.uploaded_by = current_user!();
    }

    fn relative_time(&self) -> String {
        let duration = Utc::now().signed_duration_since(&self.last_modified);
        if duration.num_seconds() < 60 {
            "<1 m".to_string()
        } else if duration.num_minutes() < 60 {
            format!("{} m", duration.num_minutes())
        } else if duration.num_hours() < 24 {
            format!("{} h", duration.num_hours())
        } else {
            format!("{} d", duration.num_days())
        }
    }

    fn modified_by(&self) -> String {
        format!(
            "By {} at {}",
            self.uploaded_by.as_deref().unwrap_or("<unknown>"),
            self.last_modified
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
        )
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct TemplateInfo {
    typst_version: String,
    /// When was the content last modified
    last_modified: DateTime<Utc>,
    /// The user that last modified the template
    modified_by: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Metadata {
    name: String,
    description: String,
    last_modified: DateTime<Utc>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Alternative {
    name: String,
    variables: IndexMap<String, Variable>,
}

impl Default for Alternative {
    fn default() -> Self {
        Self {
            name: "Base".to_string(),
            variables: IndexMap::new(),
        }
    }
}

impl Alternative {
    fn view<'a>(&'a self, edit: &Option<CurrentlyEditing>, default: bool) -> Element<'a, Message> {
        let edits = edit
            .as_ref()
            .map(|e| match &e.variable {
                EditableVariable::VariableName => Some((e.index, true, &e.value)),
                EditableVariable::VariableValue => Some((e.index, false, &e.value)),
                _ => None,
            })
            .flatten();

        let mut vars: Vec<Element<_>> = if let Some((ind, key, val)) = edits {
            self.variables
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    if i == ind {
                        if key {
                            row![
                                text_input("Name", val)
                                    .id("currentEdit")
                                    .on_input(Message::EditVariableField)
                                    .on_submit(Message::SubmitVariableEdit)
                                    .width(Length::FillPortion(1)),
                                mouse_area(
                                    container(ellipsized_text(&v.value))
                                        .padding(5)
                                        .style(container::bordered_box)
                                        .width(Length::FillPortion(3))
                                )
                                .on_press(Message::StartEdit(i, false)),
                                tooltip(
                                    container(ellipsized_text(v.relative_time()))
                                        .padding(5)
                                        .style(container::bordered_box)
                                        .width(Length::FillPortion(1)),
                                    container(text(v.modified_by())).style(container::rounded_box),
                                    tooltip::Position::Top,
                                ),
                            ]
                            .spacing(10)
                        } else {
                            let var = container(ellipsized_text(k).style(if default {
                                text::primary
                            } else {
                                text::secondary
                            }))
                            .padding(5)
                            .style(container::bordered_box)
                            .width(Length::FillPortion(1));
                            let var: Element<_> = if default {
                                mouse_area(var).on_press(Message::StartEdit(i, true)).into()
                            } else {
                                var.into()
                            };
                            row![
                                var,
                                text_input("Value", val)
                                    .id("currentEdit")
                                    .on_input(Message::EditVariableField)
                                    .on_submit(Message::SubmitVariableEdit)
                                    .width(Length::FillPortion(3)),
                                tooltip(
                                    container(ellipsized_text(v.relative_time()))
                                        .padding(5)
                                        .style(container::bordered_box)
                                        .width(Length::FillPortion(1)),
                                    container(text(v.modified_by())).style(container::rounded_box),
                                    tooltip::Position::Top,
                                ),
                            ]
                            .spacing(10)
                        }
                    } else {
                        let var = container(ellipsized_text(k).style(if default {
                            text::primary
                        } else {
                            text::secondary
                        }))
                        .padding(5)
                        .style(container::bordered_box)
                        .width(Length::FillPortion(1));
                        let var: Element<_> = if default {
                            mouse_area(var).on_press(Message::StartEdit(i, true)).into()
                        } else {
                            var.into()
                        };
                        row![
                            var,
                            mouse_area(
                                container(ellipsized_text(&v.value))
                                    .padding(5)
                                    .style(container::bordered_box)
                                    .width(Length::FillPortion(3))
                            )
                            .on_press(Message::StartEdit(i, false)),
                            tooltip(
                                container(ellipsized_text(v.relative_time()))
                                    .padding(5)
                                    .style(container::bordered_box)
                                    .width(Length::FillPortion(1)),
                                container(text(v.modified_by())).style(container::rounded_box),
                                tooltip::Position::Top,
                            ),
                        ]
                        .spacing(10)
                    }
                    .into()
                })
                .collect()
        } else {
            self.variables
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    let var = container(ellipsized_text(k).style(if default {
                        text::primary
                    } else {
                        text::secondary
                    }))
                    .padding(5)
                    .style(container::bordered_box)
                    .width(Length::FillPortion(1));
                    let var: Element<_> = if default {
                        mouse_area(var).on_press(Message::StartEdit(i, true)).into()
                    } else {
                        var.into()
                    };
                    row![
                        var,
                        mouse_area(
                            container(ellipsized_text(&v.value))
                                .padding(5)
                                .style(container::bordered_box)
                                .width(Length::FillPortion(3))
                        )
                        .on_press(Message::StartEdit(i, false)),
                        tooltip(
                            container(ellipsized_text(v.relative_time()))
                                .padding(5)
                                .style(container::bordered_box)
                                .width(Length::FillPortion(1)),
                            container(text(v.modified_by())).style(container::rounded_box),
                            tooltip::Position::Top,
                        ),
                    ]
                    .spacing(10)
                    .into()
                })
                .collect()
        };
        if !self.variables.contains_key("") && default {
            // If there is empty variable, then we can't add more empty ones
            vars.push(
                row![
                    mouse_area(
                        container(ellipsized_text("+ New").color(Color::WHITE.scale_alpha(0.4)))
                            .padding(5)
                            .style(container::bordered_box)
                            .width(Length::FillPortion(1))
                    )
                    .on_press(Message::NewVariable),
                    container(horizontal())
                        .padding(5)
                        .width(Length::FillPortion(3)),
                    container(horizontal())
                        .padding(5)
                        .width(Length::FillPortion(1)),
                ]
                .spacing(10)
                .into(),
            );
        }
        iced::widget::Column::from_vec(vars)
            .width(Length::Fill)
            .spacing(5)
            .into()
    }
}

impl Alternative {
    fn new(name: String) -> Alternative {
        Alternative {
            name,
            variables: IndexMap::new(),
        }
    }

    fn set_name(&mut self, index: usize, name: &str) -> bool {
        if self
            .variables
            .replace_index(index, name.to_string())
            .is_ok()
        {
            let v = &mut self.variables[name];
            if v.name != name {
                v.name = name.to_string();
                v.last_modified = Utc::now();
                v.modified_by = current_user!();
            }
            true
        } else {
            false
        }
    }

    fn rename(&mut self, old: &str, new: &str) {
        if old == new {
            return;
        }
        if let Some(index) = self.variables.get_index_of(old) {
            if self.variables.replace_index(index, new.to_string()).is_ok() {
                let v = &mut self.variables[new];
                v.name = new.to_string();
                v.last_modified = Utc::now();
                v.modified_by = current_user!();
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Variable {
    name: String,
    value: String,
    last_modified: DateTime<Utc>,
    modified_by: Option<String>,
}

impl Default for Variable {
    fn default() -> Self {
        Self {
            name: String::new(),
            value: String::new(),
            last_modified: Utc::now(),
            modified_by: current_user!(),
        }
    }
}

impl Variable {
    fn new(name: String, value: String) -> Self {
        Self {
            name,
            value,
            ..Default::default()
        }
    }
    fn relative_time(&self) -> String {
        let duration = Utc::now().signed_duration_since(&self.last_modified);
        if duration.num_seconds() < 60 {
            "<1 m".to_string()
        } else if duration.num_minutes() < 60 {
            format!("{} m", duration.num_minutes())
        } else if duration.num_hours() < 24 {
            format!("{} h", duration.num_hours())
        } else {
            format!("{} d", duration.num_days())
        }
    }

    fn modified_by(&self) -> String {
        format!(
            "By {} at {}",
            self.modified_by.as_deref().unwrap_or("<unknown>"),
            self.last_modified
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
        )
    }
}

async fn open_file_dialog() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .set_title("Open a file")
        .add_filter("Typst Document File (*.typdoc)", &["typdoc"])
        // Eventually support opening, rendering, and saving typst files directly as well.
        .add_filter("Typst File (*.typ)", &["typ"])
        .pick_file()
        .await
        .map(|p| p.into())
}

async fn upload_files_dialog() -> Option<Vec<PathBuf>> {
    rfd::AsyncFileDialog::new()
        .set_title("Upload a file")
        .pick_files()
        .await
        .map(|p| p.into_iter().map(|p| p.into()).collect())
}

async fn save_file_dialog(filename: String) -> Option<PathBuf> {
    let mut fd = rfd::AsyncFileDialog::new();
    if let Some(ext) = Path::new(&filename).extension() {
        let ext = ext.to_string_lossy();
        fd = fd.add_filter(format!("{} File (*.{})", ext.to_uppercase(), ext), &[ext]);
    }

    fd.add_filter("All Files (*.*)", &["*"])
        .set_file_name(filename)
        .save_file()
        .await
        .map(|p| p.into())
}

async fn csv_import_dialog() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .set_title("Import CSV")
        .add_filter("CSV File (*.csv)", &["csv"])
        .pick_file()
        .await
        .map(|p| p.into())
}
