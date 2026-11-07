//! Распаковка, перекодировка и сводка скачанного отчёта.
//!
//! Работает синхронно (вызывается в `spawn_blocking`) и потоково: строки идут из
//! распаковщика и перекодировщика прямо в файл, в памяти — только агрегаты сводки.
//!
//! - zip (продажи, доходы, счета): каждый файл архива дописывается в итоговую таблицу,
//!   заголовок пишется один раз и у следующих файлов должен совпасть;
//! - UTF-16 (статистика, отзывы: Google пишет CSV в UTF-16 с BOM) перекодируется в UTF-8;
//! - CSV читается с учётом кавычек: перевод строки внутри поля в кавычках (текст отзыва) не
//!   разрывает запись.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::composite::ToolError;

/// Предел итогового файла: защита диска от zip-бомбы.
pub const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Сколько различных значений колонки считать точно; дальше сводка пишет «не меньше».
const MAX_DISTINCT: usize = 100_000;

/// Кодировка источника.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
        }
    }

    /// По первым байтам: BOM, иначе нули в чётных или нечётных позициях (ASCII в UTF-16).
    fn detect(head: &[u8]) -> (Self, usize) {
        match head {
            [0xFF, 0xFE, ..] => (Self::Utf16Le, 2),
            [0xFE, 0xFF, ..] => (Self::Utf16Be, 2),
            [0xEF, 0xBB, 0xBF, ..] => (Self::Utf8, 3),
            [a, 0, ..] if *a != 0 => (Self::Utf16Le, 0),
            [0, b, ..] if *b != 0 => (Self::Utf16Be, 0),
            _ => (Self::Utf8, 0),
        }
    }
}

/// Что сделать с файлом.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Источник — zip, распаковать.
    pub unzip: bool,
    /// Перекодировать UTF-16 в UTF-8.
    pub to_utf8: bool,
}

/// Результат.
#[derive(Debug, Default)]
pub struct Converted {
    /// Строки данных и колонки (если файл разобран как таблица).
    pub rows: Option<u64>,
    pub columns: Vec<String>,
    /// Размер итогового файла.
    pub bytes: u64,
    /// Кодировка источника (первого файла архива).
    pub encoding: Option<Encoding>,
    /// Перекодирован ли текст.
    pub converted: bool,
    /// Файлы архива, вошедшие в итог.
    pub entries: Vec<String>,
    pub summary: Map<String, Value>,
}

/// Преобразует скачанный `source` в новый файл `out` (`create_new`). При ошибке `out`
/// удаляется.
pub fn convert(source: &Path, out: &Path, options: Options) -> Result<Converted, ToolError> {
    let mut writer = Writer::create(out)?;
    let io = |e: std::io::Error| ToolError::new(format!("could not read the report: {e}"));
    let file = File::open(source).map_err(io)?;
    let mut entries = Vec::new();
    if options.unzip {
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| ToolError::new(format!("the report is not a valid zip archive: {e}")))?;
        for index in 0..archive.len() {
            let entry = archive
                .by_index(index)
                .map_err(|e| ToolError::new(format!("could not read the zip archive: {e}")))?;
            if entry.is_dir() {
                continue;
            }
            let name = entry
                .name()
                .map(|n| n.to_string())
                .unwrap_or_else(|_| format!("file {index} of the archive"));
            writer.append(entry, &name, options.to_utf8)?;
            entries.push(name);
        }
        if entries.is_empty() {
            return Err(ToolError::new("the zip archive of the report has no files"));
        }
    } else {
        writer.append(file, "the report", options.to_utf8)?;
    }
    let mut done = writer.finish()?;
    if options.unzip {
        done.entries = entries;
    }
    Ok(done)
}

/// Режим итогового файла: таблица (UTF-8) или копия байтов (UTF-16 без перекодировки).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Empty,
    Table,
    Raw,
}

struct Writer {
    out: Option<BufWriter<File>>,
    path: PathBuf,
    keep: bool,
    mode: Mode,
    header: Option<Vec<u8>>,
    columns: Vec<String>,
    rows: u64,
    bytes: u64,
    encoding: Option<Encoding>,
    converted: bool,
    stats: Stats,
}

impl Writer {
    fn create(path: &Path) -> Result<Self, ToolError> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| ToolError::new(format!("could not create {}: {e}", path.display())))?;
        Ok(Self {
            out: Some(BufWriter::new(file)),
            path: path.to_path_buf(),
            keep: false,
            mode: Mode::Empty,
            header: None,
            columns: Vec::new(),
            rows: 0,
            bytes: 0,
            encoding: None,
            converted: false,
            stats: Stats::default(),
        })
    }

    fn append(&mut self, source: impl Read, label: &str, to_utf8: bool) -> Result<(), ToolError> {
        let io = |e: std::io::Error| ToolError::new(format!("could not read {label}: {e}"));
        let mut raw = BufReader::with_capacity(64 * 1024, source);
        let (encoding, bom) = Encoding::detect(raw.fill_buf().map_err(io)?);
        self.encoding.get_or_insert(encoding);
        match encoding {
            Encoding::Utf8 => {
                raw.consume(bom);
                self.append_table(raw, label)
            }
            Encoding::Utf16Le | Encoding::Utf16Be if to_utf8 => {
                raw.consume(bom);
                self.converted = true;
                let decoded = Utf16Reader::new(raw, encoding == Encoding::Utf16Le);
                self.append_table(BufReader::with_capacity(64 * 1024, decoded), label)
            }
            _ => self.append_raw(raw, label),
        }
    }

    fn append_raw(&mut self, mut source: impl Read, label: &str) -> Result<(), ToolError> {
        if self.mode != Mode::Empty {
            return Err(ToolError::new(
                "the archive has several UTF-16 files: they can be joined only after conversion; \
                 call again with to_utf8: true, or with unzip: false to keep the archive",
            ));
        }
        self.mode = Mode::Raw;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = source
                .read(&mut buf)
                .map_err(|e| ToolError::new(format!("could not read {label}: {e}")))?;
            if n == 0 {
                return Ok(());
            }
            self.write(&buf[..n])?;
        }
    }

    fn append_table(&mut self, mut reader: impl BufRead, label: &str) -> Result<(), ToolError> {
        if self.mode == Mode::Raw {
            return Err(ToolError::new(
                "the archive mixes UTF-16 and UTF-8 files; call again with to_utf8: true",
            ));
        }
        self.mode = Mode::Table;
        let mut record = Vec::with_capacity(4096);
        let mut header_seen = false;
        loop {
            if !read_record(&mut reader, &mut record)
                .map_err(|e| ToolError::new(format!("could not read {label}: {e}")))?
            {
                return Ok(());
            }
            let content = trim_eol(&record);
            if content.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if !header_seen {
                header_seen = true;
                match &self.header {
                    None => {
                        self.columns = split_fields(content)
                            .into_iter()
                            .map(|c| c.trim().to_string())
                            .collect();
                        self.stats = Stats::for_columns(&self.columns);
                        self.header = Some(content.to_vec());
                        let header = content.to_vec();
                        self.write_line(&header)?;
                        continue;
                    }
                    Some(header) if header.as_slice() == content => continue,
                    Some(_) => {
                        return Err(ToolError::new(format!(
                            "{label} has different columns than the first file of the archive; \
                             the files cannot be joined into one table (call again with \
                             unzip: false to keep the archive)"
                        )));
                    }
                }
            }
            self.rows += 1;
            let fields = split_fields(content);
            self.stats.observe(&fields, self.columns.len());
            let row = content.to_vec();
            self.write_line(&row)?;
        }
    }

    fn write_line(&mut self, content: &[u8]) -> Result<(), ToolError> {
        self.write(content)?;
        self.write(b"\n")
    }

    fn write(&mut self, content: &[u8]) -> Result<(), ToolError> {
        let Some(out) = self.out.as_mut() else {
            return Err(ToolError::new("the report file is already closed"));
        };
        out.write_all(content)
            .map_err(|e| ToolError::new(format!("could not write the report: {e}")))?;
        self.bytes += content.len() as u64;
        if self.bytes > MAX_OUTPUT_BYTES {
            return Err(ToolError::new(format!(
                "the unpacked report is larger than {} GiB; nothing was saved",
                MAX_OUTPUT_BYTES / (1024 * 1024 * 1024)
            )));
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Converted, ToolError> {
        if let Some(out) = self.out.take() {
            let file = out.into_inner().map_err(|e| {
                ToolError::new(format!("could not write the report: {}", e.error()))
            })?;
            file.sync_all()
                .map_err(|e| ToolError::new(format!("could not write the report: {e}")))?;
        }
        self.keep = true;
        let table = self.mode == Mode::Table;
        Ok(Converted {
            rows: table.then_some(self.rows),
            columns: std::mem::take(&mut self.columns),
            bytes: self.bytes,
            encoding: self.encoding,
            converted: self.converted,
            entries: Vec::new(),
            summary: if table {
                self.stats.summary()
            } else {
                Map::new()
            },
        })
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if !self.keep {
            // Неполный отчёт вводит в заблуждение: удаляем файл, который создали сами.
            self.out.take();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Читает одну запись CSV: строку, а если в ней открыта кавычка — и следующие строки до
/// закрывающей. `false` — конец файла.
fn read_record(reader: &mut impl BufRead, record: &mut Vec<u8>) -> std::io::Result<bool> {
    record.clear();
    let mut quotes = 0usize;
    loop {
        let start = record.len();
        let read = reader.read_until(b'\n', record)?;
        if read == 0 {
            return Ok(!record.is_empty());
        }
        quotes += record[start..].iter().filter(|b| **b == b'"').count();
        if quotes.is_multiple_of(2) {
            return Ok(true);
        }
    }
}

fn trim_eol(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Поля записи CSV (запятая, кавычки с удвоением).
pub fn split_fields(line: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(line);
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    fields.push(current);
    fields
}

/// Потоковая перекодировка UTF-16 в UTF-8. Нечётный байт и суррогатная пара на границе
/// чтения переносятся в следующий шаг; неправильные последовательности — U+FFFD.
pub struct Utf16Reader<R> {
    inner: R,
    little_endian: bool,
    odd_byte: Option<u8>,
    high_surrogate: Option<u16>,
    raw: Vec<u8>,
    out: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<R: Read> Utf16Reader<R> {
    pub fn new(inner: R, little_endian: bool) -> Self {
        Self {
            inner,
            little_endian,
            odd_byte: None,
            high_surrogate: None,
            raw: vec![0u8; 32 * 1024],
            out: Vec::with_capacity(48 * 1024),
            pos: 0,
            eof: false,
        }
    }

    fn push_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.out
            .extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }

    fn push_unit(&mut self, unit: u16) {
        if let Some(high) = self.high_surrogate.take() {
            if (0xDC00..0xE000).contains(&unit) {
                let code =
                    0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                self.push_char(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                return;
            }
            self.push_char(char::REPLACEMENT_CHARACTER);
        }
        match unit {
            0xD800..=0xDBFF => self.high_surrogate = Some(unit),
            0xDC00..=0xDFFF => self.push_char(char::REPLACEMENT_CHARACTER),
            _ => self
                .push_char(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER)),
        }
    }

    fn refill(&mut self) -> std::io::Result<()> {
        self.out.clear();
        self.pos = 0;
        let n = loop {
            match self.inner.read(&mut self.raw) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };
        if n == 0 {
            self.eof = true;
            if self.odd_byte.take().is_some() | self.high_surrogate.take().is_some() {
                self.push_char(char::REPLACEMENT_CHARACTER);
            }
            return Ok(());
        }
        let bytes = std::mem::take(&mut self.raw);
        let mut start = 0;
        if let Some(first) = self.odd_byte.take() {
            let pair = [first, bytes[0]];
            self.push_unit(self.unit(pair));
            start = 1;
        }
        let (pairs, rest) = bytes[start..n].as_chunks::<2>();
        for pair in pairs {
            self.push_unit(self.unit(*pair));
        }
        if let [last] = rest {
            self.odd_byte = Some(*last);
        }
        self.raw = bytes;
        Ok(())
    }

    fn unit(&self, pair: [u8; 2]) -> u16 {
        if self.little_endian {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    }
}

impl<R: Read> Read for Utf16Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.out.len() {
            if self.eof {
                return Ok(0);
            }
            self.refill()?;
        }
        let n = buf.len().min(self.out.len() - self.pos);
        buf[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------------------
// Сводка
// ---------------------------------------------------------------------------------------

/// Колонки даты строки (статистика, продажи, доходы, отзывы), по приоритету.
const DATE_COLUMNS: &[&str] = &[
    "Date",
    "Order Charged Date",
    "Transaction Date",
    "Review Submit Date and Time",
];
/// Суммы по валютам: (колонка суммы, колонка валюты).
const CURRENCY_COLUMNS: &[(&str, &str)] = &[
    ("Charged Amount", "Currency of Sale"),
    ("Amount (Merchant Currency)", "Merchant Currency"),
    ("Amount (Buyer Currency)", "Buyer Currency"),
];
/// Колонки-счётчики, которые суммируются (кроме `Daily …` и `… events`).
const SUM_COLUMNS: &[&str] = &[
    "New Subscriptions",
    "Cancelled Subscriptions",
    "Store listing acquisitions",
    "Store listing visitors",
    "Installers",
    "Buyers",
    "Visitors",
];
/// Колонки, для которых считается среднее.
const AVERAGE_COLUMNS: &[&str] = &["Star Rating", "Daily Average Rating"];
/// Колонки для числа различных значений: (ключ сводки, варианты имени колонки).
const DISTINCT_COLUMNS: &[(&str, &[&str])] = &[
    (
        "countries",
        &["Country", "Country of Buyer", "Buyer Country"],
    ),
    (
        "products",
        &["Product ID", "Product id", "SKU ID", "Sku Id"],
    ),
    ("packages", &["Package Name"]),
];

#[derive(Debug, Default)]
struct Stats {
    date: Option<usize>,
    min_date: Option<String>,
    max_date: Option<String>,
    sums: Vec<(String, usize, f64, bool)>,
    averages: Vec<(String, usize, f64, u64)>,
    currencies: Vec<(String, usize, usize, BTreeMap<String, f64>)>,
    distinct: Vec<(&'static str, usize, BTreeSet<String>, bool)>,
    /// Строки, число полей которых не совпало с заголовком: в сводку не входят.
    other_rows: u64,
}

fn is_counter(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (lower.starts_with("daily ") && !lower.contains("average") && !lower.contains("rating"))
        || lower.ends_with(" events")
        || SUM_COLUMNS.iter().any(|c| c.eq_ignore_ascii_case(name))
}

impl Stats {
    fn for_columns(columns: &[String]) -> Self {
        let index = |name: &str| columns.iter().position(|c| c.eq_ignore_ascii_case(name));
        Self {
            date: DATE_COLUMNS.iter().find_map(|n| index(n)),
            sums: columns
                .iter()
                .enumerate()
                .filter(|(_, name)| is_counter(name))
                .map(|(i, name)| (name.clone(), i, 0.0, false))
                .collect(),
            averages: AVERAGE_COLUMNS
                .iter()
                .filter_map(|n| index(n).map(|i| (columns[i].clone(), i, 0.0, 0)))
                .collect(),
            currencies: CURRENCY_COLUMNS
                .iter()
                .filter_map(|(amount, currency)| {
                    Some((
                        columns[index(amount)?].clone(),
                        index(amount)?,
                        index(currency)?,
                        BTreeMap::new(),
                    ))
                })
                .collect(),
            distinct: DISTINCT_COLUMNS
                .iter()
                .filter_map(|(key, names)| {
                    names
                        .iter()
                        .find_map(|n| index(n))
                        .map(|i| (*key, i, BTreeSet::new(), false))
                })
                .collect(),
            ..Self::default()
        }
    }

    fn observe(&mut self, fields: &[String], width: usize) {
        if fields.len() != width {
            self.other_rows += 1;
            return;
        }
        if let Some(date) = self
            .date
            .and_then(|i| fields.get(i))
            .and_then(|v| normalize_date(v.trim()))
        {
            if self.min_date.as_ref().is_none_or(|min| &date < min) {
                self.min_date = Some(date.clone());
            }
            if self.max_date.as_ref().is_none_or(|max| &date > max) {
                self.max_date = Some(date);
            }
        }
        for (_, index, sum, seen) in &mut self.sums {
            if let Some(value) = fields.get(*index).and_then(|v| parse_number(v)) {
                *sum += value;
                *seen = true;
            }
        }
        for (_, index, sum, count) in &mut self.averages {
            if let Some(value) = fields.get(*index).and_then(|v| parse_number(v)) {
                *sum += value;
                *count += 1;
            }
        }
        for (_, amount, currency, totals) in &mut self.currencies {
            let value = fields.get(*amount).and_then(|v| parse_number(v));
            let code = fields.get(*currency).map(|c| c.trim()).unwrap_or_default();
            if let Some(value) = value
                && !code.is_empty()
                && code.len() <= 8
            {
                // Валют немного; при неожиданном разнообразии сводка не растёт без конца.
                if totals.len() < 500 || totals.contains_key(code) {
                    *totals.entry(code.to_string()).or_default() += value;
                }
            }
        }
        for (_, index, values, overflow) in &mut self.distinct {
            if let Some(value) = fields
                .get(*index)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
            {
                if values.len() < MAX_DISTINCT {
                    values.insert(value.to_string());
                } else if !values.contains(value) {
                    *overflow = true;
                }
            }
        }
    }

    fn summary(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if let (Some(from), Some(to)) = (&self.min_date, &self.max_date) {
            out.insert("date_range".into(), json!({"from": from, "to": to}));
        }
        let totals: Map<String, Value> = self
            .sums
            .iter()
            .filter(|(_, _, _, seen)| *seen)
            .map(|(name, _, sum, _)| (name.clone(), number(*sum)))
            .collect();
        if !totals.is_empty() {
            out.insert("totals".into(), Value::Object(totals));
        }
        let averages: Map<String, Value> = self
            .averages
            .iter()
            .filter(|(_, _, _, count)| *count > 0)
            .map(|(name, _, sum, count)| (name.clone(), number(*sum / *count as f64)))
            .collect();
        if !averages.is_empty() {
            out.insert("averages".into(), Value::Object(averages));
        }
        let currencies: Map<String, Value> = self
            .currencies
            .iter()
            .filter(|(_, _, _, totals)| !totals.is_empty())
            .map(|(name, _, _, totals)| {
                let by_currency: Map<String, Value> = totals
                    .iter()
                    .map(|(code, sum)| (code.clone(), number(*sum)))
                    .collect();
                (name.clone(), Value::Object(by_currency))
            })
            .collect();
        if !currencies.is_empty() {
            out.insert("totals_by_currency".into(), Value::Object(currencies));
        }
        let distinct: Map<String, Value> = self
            .distinct
            .iter()
            .filter(|(_, _, values, _)| !values.is_empty())
            .map(|(key, _, values, overflow)| {
                let count = if *overflow {
                    json!(format!("{}+", values.len()))
                } else {
                    json!(values.len())
                };
                ((*key).to_string(), count)
            })
            .collect();
        if !distinct.is_empty() {
            out.insert("distinct".into(), Value::Object(distinct));
        }
        if self.other_rows > 0 {
            out.insert("rows_not_in_summary".into(), json!(self.other_rows));
        }
        out
    }
}

/// Число из ячейки: разделители тысяч (`,`) и пробелы убираются.
fn parse_number(value: &str) -> Option<f64> {
    let cleaned: String = value
        .trim()
        .chars()
        .filter(|c| *c != ',' && !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    cleaned.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Целое — как целое, иначе с двумя знаками.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!((value * 100.0).round() / 100.0)
    }
}

const MONTHS: &[&str] = &[
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// Дата ячейки в `YYYY-MM-DD`: `2026-10-31`, `2026-10-31T10:00:00Z`, `Oct 31, 2026`.
pub fn normalize_date(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && value.is_char_boundary(10)
        && value[..10]
            .chars()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        let month: u32 = value[5..7].parse().ok()?;
        let day: u32 = value[8..10].parse().ok()?;
        return ((1..=12).contains(&month) && (1..=31).contains(&day))
            .then(|| value[..10].to_string());
    }
    // `Oct 31, 2026` (доходы и продажи).
    let mut parts = value.split_whitespace();
    let (month, day, year) = (parts.next()?, parts.next()?, parts.next()?);
    let month = MONTHS
        .iter()
        .position(|m| month.len() >= 3 && month[..3].eq_ignore_ascii_case(m))?
        + 1;
    let day: u32 = day.trim_end_matches(',').parse().ok()?;
    let year: u32 = year.parse().ok()?;
    ((1..=31).contains(&day) && (1970..=9999).contains(&year))
        .then(|| format!("{year:04}-{month:02}-{day:02}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(text: &str) -> Vec<u8> {
        let mut out = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }

    /// Читает побайтово: проверяет перенос нечётного байта и суррогатов между чтениями.
    struct OneByte<'a>(&'a [u8]);

    impl Read for OneByte<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some((first, rest)) = self.0.split_first() else {
                return Ok(0);
            };
            buf[0] = *first;
            self.0 = rest;
            Ok(1)
        }
    }

    #[test]
    fn utf16_is_decoded_across_read_boundaries() {
        let text = "Date,Text\n2026-10-01,\"Привет 🎉\"\n";
        let bytes = utf16le(text);
        let mut decoded = String::new();
        Utf16Reader::new(OneByte(&bytes[2..]), true)
            .read_to_string(&mut decoded)
            .unwrap();
        assert_eq!(decoded, text);

        let mut be = Vec::new();
        for unit in "ok🎉".encode_utf16() {
            be.extend_from_slice(&unit.to_be_bytes());
        }
        be.push(0x00); // лишний нечётный байт в конце
        let mut decoded = String::new();
        Utf16Reader::new(&be[..], false)
            .read_to_string(&mut decoded)
            .unwrap();
        assert_eq!(decoded, "ok🎉\u{FFFD}");

        // Одинокий суррогат.
        let lone = [0x00u8, 0xD8, b'a', 0x00];
        let mut decoded = String::new();
        Utf16Reader::new(&lone[..], true)
            .read_to_string(&mut decoded)
            .unwrap();
        assert_eq!(decoded, "\u{FFFD}a");
    }

    #[test]
    fn encodings_are_detected() {
        assert_eq!(
            Encoding::detect(&[0xFF, 0xFE, b'a', 0]),
            (Encoding::Utf16Le, 2)
        );
        assert_eq!(
            Encoding::detect(&[0xFE, 0xFF, 0, b'a']),
            (Encoding::Utf16Be, 2)
        );
        assert_eq!(Encoding::detect(b"\xEF\xBB\xBFa"), (Encoding::Utf8, 3));
        assert_eq!(
            Encoding::detect(&[b'D', 0, b'a', 0]),
            (Encoding::Utf16Le, 0)
        );
        assert_eq!(Encoding::detect(b"Date"), (Encoding::Utf8, 0));
        assert_eq!(Encoding::detect(b""), (Encoding::Utf8, 0));
    }

    #[test]
    fn dates_and_fields() {
        assert_eq!(normalize_date("2026-10-31").as_deref(), Some("2026-10-31"));
        assert_eq!(
            normalize_date("2026-10-31T10:00:00Z").as_deref(),
            Some("2026-10-31")
        );
        assert_eq!(normalize_date("Oct 3, 2026").as_deref(), Some("2026-10-03"));
        assert_eq!(normalize_date("2026-13-01"), None);
        assert_eq!(normalize_date("soon"), None);
        assert_eq!(
            split_fields(b"a,\"b,c\",\"d \"\"e\"\"\""),
            ["a", "b,c", "d \"e\""]
        );
        assert_eq!(parse_number(" 1,234.50 "), Some(1234.5));
        assert_eq!(parse_number(""), None);
    }

    #[test]
    fn quoted_newlines_stay_in_one_record() {
        let data = b"a,b\n1,\"line one\nline two\"\n2,x\n";
        let mut reader = &data[..];
        let mut record = Vec::new();
        let mut records = Vec::new();
        while read_record(&mut reader, &mut record).unwrap() {
            records.push(String::from_utf8(trim_eol(&record).to_vec()).unwrap());
        }
        assert_eq!(records, ["a,b", "1,\"line one\nline two\"", "2,x"]);
    }
}
