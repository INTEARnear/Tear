use std::io::Cursor;

use ab_glyph::FontRef;
use chrono::{DateTime, Timelike, Utc};
use imageproc::{
    drawing::{draw_filled_rect_mut, draw_text_mut, text_size},
    image::{ImageFormat, Rgb, RgbImage, Rgba, load_from_memory},
    pixelops::interpolate,
    rect::Rect,
};
use tearbot_common::utils::tokens::{format_number, format_price};

pub struct Candle {
    pub opened_at: DateTime<Utc>,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

#[derive(Clone, Copy)]
pub enum QuoteCurrency {
    Usd,
    Near,
}

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const PADDING: i32 = 20;
const PLOT_TOP: i32 = 90;
const PLOT_BOTTOM: i32 = HEIGHT as i32 - 44;
const MAX_VOLUME_BAR_HEIGHT: f64 = 110.0;
const MAX_CANDLE_SPACING: f64 = 20.0;
const PRICE_GRID_LINES: f64 = 10.0;
const HOURS_BETWEEN_TIME_LABELS: u32 = 4;
const MAX_SYMBOL_LENGTH: usize = 16;
const WATERMARK_OPACITY: f32 = 0.4;

const TITLE_FONT_SIZE: f32 = 40.0;
const FONT_SIZE: f32 = 22.0;

const BACKGROUND: Rgb<u8> = Rgb([19, 23, 34]);
const GRID: Rgb<u8> = Rgb([36, 41, 55]);
const TEXT: Rgb<u8> = Rgb([178, 181, 190]);
const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
const GREEN: Rgb<u8> = Rgb([8, 153, 129]);
const RED: Rgb<u8> = Rgb([242, 54, 69]);
const DIM_GREEN: Rgb<u8> = Rgb([15, 71, 73]);
const DIM_RED: Rgb<u8> = Rgb([98, 36, 49]);

/// Draws a candlestick chart as a PNG. `candles` are sorted from the oldest, there has to be at
/// least one, and all prices have to be positive.
pub fn draw_chart(symbol: &str, quote: QuoteCurrency, candles: &[Candle]) -> Vec<u8> {
    let (quote_symbol, price_prefix) = match quote {
        QuoteCurrency::Usd => ("USD", "$"),
        QuoteCurrency::Near => ("NEAR", ""),
    };
    let bold = FontRef::try_from_slice(include_bytes!("../assets/Roboto-Bold.ttf")).unwrap();
    let light = FontRef::try_from_slice(include_bytes!("../assets/Roboto-Light.ttf")).unwrap();
    let mut image = RgbImage::from_pixel(WIDTH, HEIGHT, BACKGROUND);

    // Drawn first, so that it's behind the price labels and the candles
    let watermark = load_from_memory(include_bytes!("../assets/intear-logo.png"))
        .unwrap()
        .into_rgba8();
    let watermark_left = WIDTH - PADDING as u32 - watermark.width();
    let watermark_top = HEIGHT - PADDING as u32 - watermark.height();
    for (x, y, &Rgba([r, g, b, alpha])) in watermark.enumerate_pixels() {
        let opacity = alpha as f32 / 255.0 * WATERMARK_OPACITY;
        let pixel = image.get_pixel_mut(watermark_left + x, watermark_top + y);
        *pixel = interpolate(Rgb([r, g, b]), *pixel, opacity);
    }

    let first = candles.first().expect("No candles to draw");
    let last = candles.last().expect("No candles to draw");
    let lowest = candles.iter().map(|c| c.low).fold(f64::INFINITY, f64::min);
    let highest = candles.iter().map(|c| c.high).fold(0.0, f64::max);
    let margin = ((highest - lowest) * 0.05).max(highest * 0.005);
    let (bottom_price, top_price) = ((lowest - margin).max(0.0), highest + margin);
    let price_to_y = |price: f64| {
        let fraction = (price - bottom_price) / (top_price - bottom_price);
        PLOT_BOTTOM - (fraction * (PLOT_BOTTOM - PLOT_TOP) as f64).round() as i32
    };

    let price_step = round_step((top_price - bottom_price) / PRICE_GRID_LINES);
    let grid_prices = (0..)
        .map(|i| ((bottom_price / price_step).ceil() + i as f64) * price_step)
        .take_while(|price| *price < top_price)
        .collect::<Vec<_>>();
    let grid_decimals = -price_step.log10().floor().clamp(-20.0, 0.0) as usize;
    let format_grid_price =
        |price: f64| format!("{price_prefix}{}", format_number(price, grid_decimals));
    let last_price = format!("{price_prefix}{}", format_price(last.close));
    let price_labels_width = grid_prices
        .iter()
        .map(|price| text_size(FONT_SIZE, &light, &format_grid_price(*price)).0)
        .chain([text_size(FONT_SIZE, &bold, &last_price).0])
        .max()
        .unwrap() as i32;
    let plot_right = WIDTH as i32 - PADDING * 2 - price_labels_width;

    let last_price_y = price_to_y(last.close);
    let label_height = FONT_SIZE as i32 + 8;
    for price in grid_prices {
        let y = price_to_y(price);
        fill(&mut image, 0, y, plot_right, 1, GRID);
        if (y - last_price_y).abs() > label_height {
            let label = format_grid_price(price);
            draw_price_label(&mut image, plot_right, y, TEXT, &light, &label);
        }
    }

    let candle_spacing =
        ((plot_right - PADDING) as f64 / candles.len() as f64).min(MAX_CANDLE_SPACING);
    let candle_width = ((candle_spacing * 0.7) as i32).max(1);
    let max_volume = candles.iter().map(|c| c.volume).fold(0.0, f64::max);
    for (i, candle) in candles.iter().enumerate() {
        let left = plot_right - ((candles.len() - i) as f64 * candle_spacing) as i32;
        let middle = left + candle_width / 2;

        if candle.opened_at.minute() == 0
            && candle.opened_at.hour() % HOURS_BETWEEN_TIME_LABELS == 0
        {
            let format = match candle.opened_at.hour() {
                0 => "%b %-d",
                _ => "%H:%M",
            };
            let label = candle.opened_at.format(format).to_string();
            let label_left = middle - text_size(FONT_SIZE, &light, &label).0 as i32 / 2;
            fill(
                &mut image,
                middle,
                PLOT_TOP,
                1,
                PLOT_BOTTOM - PLOT_TOP,
                GRID,
            );
            if label_left > 0 {
                draw_text_mut(
                    &mut image,
                    TEXT,
                    label_left,
                    PLOT_BOTTOM + 10,
                    FONT_SIZE,
                    &light,
                    &label,
                );
            }
        }

        let (color, volume_color) = if candle.close >= candle.open {
            (GREEN, DIM_GREEN)
        } else {
            (RED, DIM_RED)
        };
        if max_volume > 0.0 {
            let height = (candle.volume / max_volume * MAX_VOLUME_BAR_HEIGHT) as i32;
            let top = PLOT_BOTTOM - height;
            fill(&mut image, left, top, candle_width, height, volume_color);
        }
        let (high_y, low_y) = (price_to_y(candle.high), price_to_y(candle.low));
        fill(&mut image, middle, high_y, 1, low_y - high_y, color);
        let body_top = price_to_y(candle.open.max(candle.close));
        let body_bottom = price_to_y(candle.open.min(candle.close));
        let body_height = (body_bottom - body_top).max(1);
        fill(&mut image, left, body_top, candle_width, body_height, color);
    }

    let change = last.close / first.open - 1.0;
    let change_color = if change >= 0.0 { GREEN } else { RED };
    for x in (0..plot_right).step_by(8) {
        fill(&mut image, x, last_price_y, 4, 1, change_color);
    }
    fill(
        &mut image,
        plot_right,
        last_price_y - label_height / 2,
        WIDTH as i32 - plot_right,
        label_height,
        change_color,
    );
    draw_price_label(
        &mut image,
        plot_right,
        last_price_y,
        WHITE,
        &bold,
        &last_price,
    );

    let symbol = symbol.chars().take(MAX_SYMBOL_LENGTH).collect::<String>();
    let title = format!("{symbol}/{quote_symbol}");
    let title_y = 22;
    draw_text_mut(
        &mut image,
        WHITE,
        PADDING,
        title_y,
        TITLE_FONT_SIZE,
        &bold,
        &title,
    );
    let hours = (last.opened_at - first.opened_at).num_hours() + 1;
    let summary = format!("{last_price}  {:+.2}% in {hours}h", change * 100.0);
    let summary_x = PADDING * 2 + text_size(TITLE_FONT_SIZE, &bold, &title).0 as i32;
    let summary_font_size = 28.0;
    draw_text_mut(
        &mut image,
        change_color,
        summary_x,
        title_y + 10,
        summary_font_size,
        &bold,
        &summary,
    );
    let resolution = "15m candles, UTC";
    let resolution_width = text_size(FONT_SIZE, &light, resolution).0 as i32;
    draw_text_mut(
        &mut image,
        TEXT,
        WIDTH as i32 - PADDING - resolution_width,
        title_y + 14,
        FONT_SIZE,
        &light,
        resolution,
    );

    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png).unwrap();
    png.into_inner()
}

/// Rounds up to 1, 2, or 5 times a power of 10
fn round_step(step: f64) -> f64 {
    let magnitude = 10f64.powf(step.log10().floor());
    let multiplier = [1.0, 2.0, 5.0]
        .into_iter()
        .find(|multiplier| multiplier * magnitude >= step)
        .unwrap_or(10.0);
    multiplier * magnitude
}

fn fill(image: &mut RgbImage, x: i32, y: i32, width: i32, height: i32, color: Rgb<u8>) {
    if width > 0 && height > 0 {
        let rect = Rect::at(x, y).of_size(width as u32, height as u32);
        draw_filled_rect_mut(image, rect, color);
    }
}

fn draw_price_label(
    image: &mut RgbImage,
    plot_right: i32,
    y: i32,
    color: Rgb<u8>,
    font: &FontRef,
    label: &str,
) {
    let top = y - FONT_SIZE as i32 / 2;
    draw_text_mut(
        image,
        color,
        plot_right + PADDING,
        top,
        FONT_SIZE,
        font,
        label,
    );
}
