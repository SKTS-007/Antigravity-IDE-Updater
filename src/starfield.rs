use eframe::egui::{self, Color32, Pos2, Rect, Vec2};

#[derive(Clone, Copy)]
struct Star {
    nx: f32,
    ny: f32,
    layer: u8,
    phase: f32,
    speed: f32,
    tint: Color32,
}

#[derive(Clone, Copy)]
struct ShootingStar {
    start_x: f32,
    start_y: f32,
    vx: f32,
    vy: f32,
    born: f64,
    duration: f32,
    length: f32,
}

pub struct Starfield {
    stars: Vec<Star>,
    meteors: Vec<ShootingStar>,
    next_meteor_at: f64,
    rng_state: u64,
}

impl Starfield {
    pub fn new() -> Self {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next_f32 = || -> f32 {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
            ((v >> 40) as f32) / ((1u64 << 24) as f32)
        };

        let palette = [
            Color32::from_rgb(235, 242, 255), // starlight white
            Color32::from_rgb(170, 210, 255), // ice blue
            Color32::from_rgb(255, 232, 185), // warm gold
            Color32::from_rgb(198, 185, 255), // soft violet
        ];

        let mut stars = Vec::with_capacity(115);
        for i in 0..115 {
            let roll = next_f32();
            let layer = if roll < 0.62 {
                0
            } else if roll < 0.90 {
                1
            } else {
                2
            };
            stars.push(Star {
                nx: next_f32(),
                ny: next_f32(),
                layer,
                phase: next_f32() * std::f32::consts::TAU,
                speed: 0.9 + next_f32() * 2.4,
                tint: palette[i % palette.len()],
            });
        }

        Self {
            stars,
            meteors: Vec::with_capacity(4),
            next_meteor_at: 1.5,
            rng_state: state,
        }
    }

    fn next_rand(&mut self) -> f32 {
        self.rng_state ^= self.rng_state >> 12;
        self.rng_state ^= self.rng_state << 25;
        self.rng_state ^= self.rng_state >> 27;
        let v = self.rng_state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((v >> 40) as f32) / ((1u64 << 24) as f32)
    }

    pub fn paint(&mut self, painter: &egui::Painter, rect: Rect, time: f64, pointer: Option<Pos2>) {
        // 1. Deep night-sky vertical pixel-band gradient
        let bands = 24;
        let band_h = (rect.height() / bands as f32).ceil();
        for i in 0..bands {
            let t = i as f32 / (bands - 1) as f32;
            let r = (7.0 + t * 11.0) as u8;
            let g = (10.0 + t * 16.0) as u8;
            let b = (22.0 + t * 28.0) as u8;
            let y0 = rect.top() + i as f32 * band_h;
            let band_rect = Rect::from_min_size(
                Pos2::new(rect.left(), y0),
                Vec2::new(rect.width(), band_h + 1.0),
            );
            painter.rect_filled(band_rect, 0.0, Color32::from_rgb(r, g, b));
        }

        // Subtle pixel-quantized nebula glow patches
        let glow_spots = [
            (0.20, 0.25, 110.0, Color32::from_rgba_unmultiplied(45, 78, 155, 14)),
            (0.78, 0.35, 130.0, Color32::from_rgba_unmultiplied(88, 56, 150, 12)),
            (0.50, 0.80, 150.0, Color32::from_rgba_unmultiplied(32, 95, 135, 10)),
        ];
        for (gx, gy, radius, col) in glow_spots {
            let center = Pos2::new(
                (rect.left() + rect.width() * gx).round(),
                (rect.top() + rect.height() * gy).round(),
            );
            painter.circle_filled(center, radius, col);
        }

        // Subtle pointer parallax
        let parallax = pointer
            .map(|p| {
                let dx = ((p.x - rect.center().x) / rect.width().max(1.0)).clamp(-0.5, 0.5);
                let dy = ((p.y - rect.center().y) / rect.height().max(1.0)).clamp(-0.5, 0.5);
                Vec2::new(-dx * 8.0, -dy * 6.0)
            })
            .unwrap_or(Vec2::ZERO);

        let t_f32 = time as f32;

        // 2. Twinkling pixel stars
        for star in &self.stars {
            let depth = match star.layer {
                0 => 0.35,
                1 => 0.70,
                _ => 1.15,
            };
            let px = (rect.left() + star.nx * rect.width() + parallax.x * depth).round();
            let py = (rect.top() + star.ny * rect.height() + parallax.y * depth).round();
            if !rect.contains(Pos2::new(px, py)) {
                continue;
            }

            let wave = ((t_f32 * star.speed + star.phase).sin() + 1.0) * 0.5;
            let alpha = match star.layer {
                0 => (45.0 + wave * 95.0) as u8,
                1 => (90.0 + wave * 135.0) as u8,
                _ => (135.0 + wave * 120.0) as u8,
            };
            let col = Color32::from_rgba_unmultiplied(star.tint.r(), star.tint.g(), star.tint.b(), alpha);

            match star.layer {
                0 => {
                    painter.rect_filled(
                        Rect::from_min_size(Pos2::new(px, py), Vec2::splat(1.5)),
                        0.0,
                        col,
                    );
                }
                1 => {
                    painter.rect_filled(
                        Rect::from_min_size(Pos2::new(px, py), Vec2::splat(2.0)),
                        0.0,
                        col,
                    );
                }
                _ => {
                    // Crisp pixel cross star
                    painter.rect_filled(
                        Rect::from_min_size(Pos2::new(px, py), Vec2::splat(2.0)),
                        0.0,
                        col,
                    );
                    if wave > 0.45 {
                        let arm_alpha = ((wave - 0.45) * 280.0).min(190.0) as u8;
                        let arm_col = Color32::from_rgba_unmultiplied(
                            star.tint.r(),
                            star.tint.g(),
                            star.tint.b(),
                            arm_alpha,
                        );
                        for (ox, oy) in [(-2.0, 0.0), (2.0, 0.0), (0.0, -2.0), (0.0, 2.0)] {
                            painter.rect_filled(
                                Rect::from_min_size(Pos2::new(px + ox, py + oy), Vec2::splat(1.5)),
                                0.0,
                                arm_col,
                            );
                        }
                    }
                }
            }
        }

        // 3. Shooting stars / pixel meteors
        if time >= self.next_meteor_at {
            let sx = rect.left() + (0.15 + self.next_rand() * 0.75) * rect.width();
            let sy = rect.top() + (0.04 + self.next_rand() * 0.35) * rect.height();
            let dir_x = if sx > rect.center().x { -1.0 } else { 1.0 };
            let speed = 340.0 + self.next_rand() * 220.0;
            let vy = speed * (0.45 + self.next_rand() * 0.25);
            let duration = 0.65 + self.next_rand() * 0.35;
            let length = 56.0 + self.next_rand() * 44.0;
            self.meteors.push(ShootingStar {
                start_x: sx,
                start_y: sy,
                vx: dir_x * speed,
                vy,
                born: time,
                duration,
                length,
            });
            self.next_meteor_at = time + 2.4 + (self.next_rand() as f64) * 3.8;
        }

        self.meteors.retain(|m| time - m.born <= m.duration as f64);
        for m in &self.meteors {
            let age = (time - m.born) as f32;
            let progress = (age / m.duration).clamp(0.0, 1.0);
            let fade = if progress < 0.2 {
                progress / 0.2
            } else {
                (1.0 - progress) / 0.8
            };
            let head = Pos2::new(m.start_x + m.vx * age, m.start_y + m.vy * age);
            let norm = Vec2::new(m.vx, m.vy).normalized();

            let steps = 14;
            for s in 0..steps {
                let frac = s as f32 / steps as f32;
                let dist = frac * m.length;
                let px = ((head.x - norm.x * dist) / 2.0).round() * 2.0;
                let py = ((head.y - norm.y * dist) / 2.0).round() * 2.0;
                let a = ((1.0 - frac).powf(1.5) * fade * 235.0) as u8;
                let c = if s < 2 {
                    Color32::from_rgba_unmultiplied(255, 250, 235, a)
                } else {
                    Color32::from_rgba_unmultiplied(150, 210, 255, a)
                };
                let size = if s == 0 { 3.0 } else { 2.0 };
                painter.rect_filled(Rect::from_min_size(Pos2::new(px, py), Vec2::splat(size)), 0.0, c);
            }
        }
    }
}
