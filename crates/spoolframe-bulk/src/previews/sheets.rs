//! Tiles packed into sheets: a grid of [`COLUMNS`] × [`ROWS`] frames in one
//! JPEG, row by row, so a client fetches a few images per film rather than
//! hundreds. The last sheet is filled only as far as there are tiles; the
//! rest of it is black.

use std::io::Cursor;
use std::sync::Arc;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{GenericImage, ImageReader, Limits, RgbImage};

/// Tiles across a sheet.
pub const COLUMNS: u32 = 10;
/// Tiles down a sheet.
pub const ROWS: u32 = 10;
/// How wide each tile is; its height keeps the picture's shape.
pub const TILE_WIDTH: u32 = 320;
/// JPEG quality of a sheet. Tiles are seen small and briefly, under a
/// moving pointer: 70 keeps a two-hour film's sheets to a few MB.
const QUALITY: u8 = 70;

/// Tiles per sheet.
pub const PER_SHEET: u32 = COLUMNS * ROWS;

/// What [`pack`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packed {
    pub tile_width: u32,
    pub tile_height: u32,
    /// How many tiles there are, over every sheet.
    pub count: u32,
    /// JPEG sheets, in order.
    pub sheets: Vec<Vec<u8>>,
}

/// The widest or tallest tile decoded: a PMS's index frames are far
/// smaller, and a decoded tile is scaled to the first's size anyway.
const TILE_MOST_SIDE: u32 = 4096;
/// The most one tile's decode may allocate.
const TILE_MOST_ALLOC: u64 = 64 << 20;

/// The most a set's sheets may take, encoded: past it the set is refused
/// as its file's failure. A film's sheet is about half a MB (a three-hour
/// film at 5 s is about 10 MB, [`super::cache::LARGEST`]), so this holds
/// a three-hour film at 2 s twice over, or a 48-hour recording at 10 s of
/// plain pictures. A crafted file (tall tiles of noise, a 48-hour length
/// and two keyframes) made hundreds of 10 MB sheets, all held in memory
/// (review 2026-12 bulk P2-2). A set this large is past what the disk
/// tier keeps anyway, so the cap costs a real film little.
pub const SET_MOST_BYTES: u64 = 4 * super::cache::LARGEST;

/// One tile decoded, held to [`TILE_MOST_SIDE`] and [`TILE_MOST_ALLOC`]: a
/// tile can be a PMS's JPEG, and the image crate's own limit is 512 MiB
/// with no cap on the size (review 2026-10-11 L22).
fn decode(bytes: &[u8]) -> image::ImageResult<image::DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(TILE_MOST_SIDE);
    limits.max_image_height = Some(TILE_MOST_SIDE);
    limits.max_alloc = Some(TILE_MOST_ALLOC);
    reader.limits(limits);
    reader.decode()
}

/// `tiles` (encoded images, in time order) packed into sheets: a
/// [`Packer`] given every tile, for tiles that are all in memory already
/// (a catalog's index).
pub fn pack(tiles: impl IntoIterator<Item = Arc<[u8]>>) -> Result<Packed, String> {
    let mut packer = Packer::default();
    for tile in tiles {
        if packer.push(tile) {
            packer.pack_sheet()?;
        }
    }
    packer.finish()
}

/// Tiles (encoded images, in time order) packed into sheets one sheet at
/// a time: [`Self::push`] holds at most a sheet's tiles, which
/// [`Self::pack_sheet`] encodes into a sheet and drops. So making a set
/// holds a sheet's tiles and the sheets made so far, not every tile of
/// the film: a 12-hour film at one second is 43,200 tiles, near a GB of
/// JPEGs, and its sheets a fraction of that (review R4-9).
///
/// Every tile takes the first one's size: they are frames of one film,
/// and one that differs (a part in another aspect ratio) is scaled to
/// fit. A tile that is the same bytes as the one before it (an index with
/// fewer frames than tiles, a time with no frame) is decoded once.
///
/// The sheets made are held to [`SET_MOST_BYTES`]: the sheet that passes
/// it is refused, so no more than that and one sheet is ever held.
pub struct Packer {
    /// The first tile's size, once it is decoded.
    size: Option<(u32, u32)>,
    /// Tiles not packed yet: at most [`PER_SHEET`].
    pending: Vec<Arc<[u8]>>,
    /// The last tile decoded, held so that its bytes are not freed and
    /// another tile's taken for them.
    last: Option<(Arc<[u8]>, RgbImage)>,
    sheets: Vec<Vec<u8>>,
    /// What [`Self::sheets`] take, and the most they may.
    bytes: u64,
    most_bytes: u64,
    /// Tiles pushed, over every sheet.
    count: u32,
    /// The most tiles [`Self::pending`] held at once.
    #[cfg(test)]
    held_most: usize,
}

impl Default for Packer {
    fn default() -> Self {
        Self {
            size: None,
            pending: Vec::new(),
            last: None,
            sheets: Vec::new(),
            bytes: 0,
            most_bytes: SET_MOST_BYTES,
            count: 0,
            #[cfg(test)]
            held_most: 0,
        }
    }
}

impl Packer {
    /// A packer that holds its sheets to `most_bytes`, for a test that
    /// passes the cap with a few small sheets.
    #[cfg(test)]
    pub(crate) fn with_most_bytes(most_bytes: u64) -> Self {
        Self {
            most_bytes,
            ..Self::default()
        }
    }

    /// `tile` added; `true` when a sheet's tiles are held, for
    /// [`Self::pack_sheet`] before the next push.
    pub fn push(&mut self, tile: Arc<[u8]>) -> bool {
        debug_assert!(
            self.pending.len() < PER_SHEET as usize,
            "a full sheet not packed"
        );
        self.pending.push(tile);
        self.count += 1;
        #[cfg(test)]
        {
            self.held_most = self.held_most.max(self.pending.len());
        }
        self.pending.len() == PER_SHEET as usize
    }

    /// The tiles held packed into the next sheet; the last sheet, when
    /// they are fewer than a sheet's, black past them.
    pub fn pack_sheet(&mut self) -> Result<(), String> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let (tile_width, tile_height) = self.size()?;
        let n = self.sheets.len();
        let first_at = n * PER_SHEET as usize;
        let mut sheet = RgbImage::new(tile_width * COLUMNS, tile_height * ROWS);
        for (i, bytes) in std::mem::take(&mut self.pending).into_iter().enumerate() {
            let at = first_at + i;
            let same = self
                .last
                .as_ref()
                .is_some_and(|(last, _)| Arc::ptr_eq(last, &bytes));
            if !same {
                let mut tile = decode(&bytes)
                    .map_err(|e| format!("tile {at}: {e}"))?
                    .to_rgb8();
                if tile.dimensions() != (tile_width, tile_height) {
                    tile = image::imageops::resize(
                        &tile,
                        tile_width,
                        tile_height,
                        FilterType::Triangle,
                    );
                }
                self.last = Some((bytes, tile));
            }
            let tile = &self.last.as_ref().expect("decoded above").1;
            let i = i as u32;
            sheet
                .copy_from(
                    tile,
                    (i % COLUMNS) * tile_width,
                    (i / COLUMNS) * tile_height,
                )
                .map_err(|e| format!("tile {at}: {e}"))?;
        }
        let mut out = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut out, QUALITY)
            .encode_image(&sheet)
            .map_err(|e| format!("sheet {n}: {e}"))?;
        let out = out.into_inner();
        self.bytes += out.len() as u64;
        if self.bytes > self.most_bytes {
            // Nothing more of this set is wanted: what is held is let go.
            self.sheets = Vec::new();
            return Err(format!(
                "sheet {n}: the sheets pass {} MB, more than a film's",
                self.most_bytes >> 20
            ));
        }
        self.sheets.push(out);
        Ok(())
    }

    /// Every sheet, the tiles still held packed into the last.
    pub fn finish(mut self) -> Result<Packed, String> {
        if self.count == 0 {
            return Err("no tiles".into());
        }
        self.pack_sheet()?;
        let (tile_width, tile_height) = self.size()?;
        Ok(Packed {
            tile_width,
            tile_height,
            count: self.count,
            sheets: self.sheets,
        })
    }

    /// The most tiles held at once, unpacked.
    #[cfg(test)]
    pub fn held_most(&self) -> usize {
        self.held_most
    }

    /// Every tile's size: the first's, decoded when the first sheet is
    /// packed.
    fn size(&mut self) -> Result<(u32, u32), String> {
        if let Some(size) = self.size {
            return Ok(size);
        }
        let first = self.pending.first().ok_or("no tiles")?;
        let first = decode(first).map_err(|e| format!("tile 0: {e}"))?;
        let (tile_width, tile_height) = (first.width(), first.height());
        if tile_width == 0 || tile_height == 0 {
            return Err("tile 0 is empty".into());
        }
        // Every sheet is ten by ten of these (PX-09 finding 26): the height is
        // the film's own shape, which a crafted file sets.
        if tile_width > TILE_WIDTH || tile_height > 2 * tile_width {
            return Err(format!(
                "tile 0 is {tile_width}×{tile_height}: no film is that shape"
            ));
        }
        self.size = Some((tile_width, tile_height));
        Ok((tile_width, tile_height))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::Rgb;

    /// A JPEG tile of one colour.
    pub(crate) fn tile(width: u32, height: u32, grey: u8) -> Vec<u8> {
        let img = RgbImage::from_pixel(width, height, Rgb([grey, grey, grey]));
        let mut out = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&img)
            .unwrap();
        out.into_inner()
    }

    /// Tiles as [`pack`] takes them, each its own bytes.
    pub(crate) fn arcs(tiles: &[Vec<u8>]) -> Vec<Arc<[u8]>> {
        tiles.iter().map(|t| Arc::from(t.as_slice())).collect()
    }

    /// The mean grey of tile `i` of a sheet.
    pub(crate) fn grey_at(sheet: &[u8], i: u32, width: u32, height: u32) -> u8 {
        let sheet = image::load_from_memory(sheet).unwrap().to_rgb8();
        let (x, y) = ((i % COLUMNS) * width, (i / COLUMNS) * height);
        let sum: u64 = (0..height)
            .flat_map(|dy| (0..width).map(move |dx| (dx, dy)))
            .map(|(dx, dy)| u64::from(sheet.get_pixel(x + dx, y + dy).0[0]))
            .sum();
        (sum / u64::from(width * height)) as u8
    }

    #[test]
    fn tiles_fill_sheets_row_by_row_and_the_last_sheet_part_way() {
        // 150 tiles: one full sheet and half of another.
        let tiles: Vec<_> = (0..150)
            .map(|i| tile(32, 18, (i % 2) as u8 * 200))
            .collect();
        let packed = pack(arcs(&tiles)).unwrap();
        assert_eq!((packed.tile_width, packed.tile_height), (32, 18));
        assert_eq!(packed.count, 150);
        assert_eq!(packed.sheets.len(), 2);
        let sheet = image::load_from_memory(&packed.sheets[1]).unwrap();
        assert_eq!((sheet.width(), sheet.height()), (320, 180));
        // Tile 113 is the 14th of sheet 1: row 1, column 3, odd, so light.
        assert!(grey_at(&packed.sheets[1], 13, 32, 18) > 180);
        assert!(grey_at(&packed.sheets[1], 12, 32, 18) < 20);
        // Past the last tile, black.
        assert!(grey_at(&packed.sheets[1], 51, 32, 18) < 20);
    }

    #[test]
    fn a_tile_of_another_size_is_scaled_to_the_first() {
        let packed = pack(arcs(&[tile(32, 18, 0), tile(64, 48, 255)])).unwrap();
        assert_eq!((packed.tile_width, packed.tile_height), (32, 18));
        assert!(grey_at(&packed.sheets[0], 1, 32, 18) > 230);
    }

    /// PX-09 finding 26 (B-7): a sheet is ten tiles by ten of the first
    /// tile's size, and the first tile's height is the film's own shape:
    /// a crafted aspect ratio made a sheet of gigabytes. A tile is at most
    /// [`TILE_WIDTH`] wide and twice as tall as it is wide.
    #[test]
    fn a_first_tile_of_no_film_s_shape_is_refused() {
        assert!(pack(arcs(&[tile(32, 4000, 0)])).is_err());
        assert!(pack(arcs(&[tile(4000, 18, 0)])).is_err());
        // A portrait film, half as wide as it is tall, is still one.
        assert!(pack(arcs(&[tile(32, 64, 0)])).is_ok());
    }

    /// Every tile is decoded under limits, not only the first: a later
    /// one past them is refused. Review 2026-10-11 L22.
    #[test]
    fn a_later_tile_past_the_limits_is_refused() {
        let tiles = [tile(320, 180, 0), tile(TILE_MOST_SIDE + 1, 1, 0)];
        let err = pack(arcs(&tiles)).unwrap_err();
        assert!(err.starts_with("tile 1:"), "{err}");
    }

    /// Bulk P2-2: a set's sheets are held to a cap. Noise tiles keep
    /// each sheet large, as a crafted file's are; the sheet that passes
    /// the cap is refused and nothing past it is made.
    #[test]
    fn a_set_past_its_bytes_is_refused_at_the_sheet_that_passes_them() {
        let noise = |seed: u32| {
            let img = RgbImage::from_fn(64, 128, |x, y| {
                let v = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ seed)
                    .wrapping_mul(2_246_822_519);
                Rgb([(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8])
            });
            let mut out = Cursor::new(Vec::new());
            JpegEncoder::new_with_quality(&mut out, 95)
                .encode_image(&img)
                .unwrap();
            out.into_inner()
        };
        let one_sheet = pack(arcs(&(0..PER_SHEET).map(noise).collect::<Vec<_>>()))
            .unwrap()
            .sheets[0]
            .len() as u64;
        // Room for two sheets, not three.
        let mut packer = Packer::with_most_bytes(one_sheet * 5 / 2);
        let mut made = 0;
        let err = loop {
            let tile: Arc<[u8]> = noise(made).into();
            made += 1;
            if packer.push(tile)
                && let Err(e) = packer.pack_sheet()
            {
                break e;
            }
            assert!(made < 10 * PER_SHEET, "the cap never held");
        };
        assert!(err.starts_with("sheet 2:"), "{err}");
        assert_eq!(made, 3 * PER_SHEET);
        assert!(packer.sheets.is_empty(), "the sheets made are let go");
    }

    #[test]
    fn no_tiles_is_an_error() {
        assert!(pack([]).is_err());
    }
}
