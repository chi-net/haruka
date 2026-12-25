use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    Json,
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use crate::{entity::metro_map, AppState};

type HandlerResult<T> = Result<T, (StatusCode, String)>;

fn err500(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn bad_request(msg: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.to_string())
}

#[derive(Clone, Copy)]
pub(crate) struct MetroCitySpec {
    pub code: &'static str,
    pub pinyin: &'static str,
    pub name: &'static str,
    pub community_slug: Option<&'static str>,
}

/// Curated catalog of Mainland China + Hong Kong metro cities (Amap city_code + pinyin + optional rmp-gallery slug).
pub(crate) const CITIES: &[MetroCitySpec] = &[
    MetroCitySpec {
        code: "1100",
        pinyin: "beijing",
        name: "北京",
        community_slug: Some("beijing"),
    },
    MetroCitySpec {
        code: "3100",
        pinyin: "shanghai",
        name: "上海",
        community_slug: Some("shanghai"),
    },
    MetroCitySpec {
        code: "4401",
        pinyin: "guangzhou",
        name: "广州",
        community_slug: Some("guangzhou"),
    },
    MetroCitySpec {
        code: "4403",
        pinyin: "shenzhen",
        name: "深圳",
        community_slug: Some("shenzhen"),
    },
    MetroCitySpec {
        code: "8100",
        pinyin: "xianggang",
        name: "香港",
        community_slug: Some("hongkong"),
    },
    MetroCitySpec {
        code: "3301",
        pinyin: "hangzhou",
        name: "杭州",
        community_slug: Some("hangzhou"),
    },
    MetroCitySpec {
        code: "5101",
        pinyin: "chengdu",
        name: "成都",
        community_slug: Some("chengdu"),
    },
    MetroCitySpec {
        code: "5000",
        pinyin: "chongqing",
        name: "重庆",
        community_slug: Some("chongqing"),
    },
    MetroCitySpec {
        code: "4201",
        pinyin: "wuhan",
        name: "武汉",
        community_slug: Some("wuhan"),
    },
    MetroCitySpec {
        code: "3201",
        pinyin: "nanjing",
        name: "南京",
        community_slug: Some("nanjing"),
    },
    MetroCitySpec {
        code: "1200",
        pinyin: "tianjin",
        name: "天津",
        community_slug: Some("tianjin"),
    },
    MetroCitySpec {
        code: "3205",
        pinyin: "suzhou",
        name: "苏州",
        community_slug: Some("suzhou"),
    },
    MetroCitySpec {
        code: "6101",
        pinyin: "xian",
        name: "西安",
        community_slug: Some("xian"),
    },
    MetroCitySpec {
        code: "4301",
        pinyin: "changsha",
        name: "长沙",
        community_slug: Some("changsha"),
    },
    MetroCitySpec {
        code: "4101",
        pinyin: "zhengzhou",
        name: "郑州",
        community_slug: Some("zhengzhou"),
    },
    MetroCitySpec {
        code: "3702",
        pinyin: "qingdao",
        name: "青岛",
        community_slug: Some("qingdao"),
    },
    MetroCitySpec {
        code: "2101",
        pinyin: "shenyang",
        name: "沈阳",
        community_slug: Some("shenyang"),
    },
    MetroCitySpec {
        code: "2102",
        pinyin: "dalian",
        name: "大连",
        community_slug: Some("dalian"),
    },
    MetroCitySpec {
        code: "2301",
        pinyin: "haerbin",
        name: "哈尔滨",
        community_slug: Some("harbin"),
    },
    MetroCitySpec {
        code: "2201",
        pinyin: "changchun",
        name: "长春",
        community_slug: Some("changchun"),
    },
    MetroCitySpec {
        code: "3401",
        pinyin: "hefei",
        name: "合肥",
        community_slug: Some("hefei"),
    },
    MetroCitySpec {
        code: "3501",
        pinyin: "fuzhou",
        name: "福州",
        community_slug: Some("fuzhou"),
    },
    MetroCitySpec {
        code: "3502",
        pinyin: "xiamen",
        name: "厦门",
        community_slug: Some("xiamen"),
    },
    MetroCitySpec {
        code: "3302",
        pinyin: "ningbo",
        name: "宁波",
        community_slug: Some("ningbo"),
    },
    MetroCitySpec {
        code: "3202",
        pinyin: "wuxi",
        name: "无锡",
        community_slug: Some("wuxi"),
    },
    MetroCitySpec {
        code: "5301",
        pinyin: "kunming",
        name: "昆明",
        community_slug: Some("kunming"),
    },
    MetroCitySpec {
        code: "4501",
        pinyin: "nanning",
        name: "南宁",
        community_slug: Some("nanning"),
    },
    MetroCitySpec {
        code: "5201",
        pinyin: "guiyang",
        name: "贵阳",
        community_slug: Some("guiyang"),
    },
    MetroCitySpec {
        code: "3601",
        pinyin: "nanchang",
        name: "南昌",
        community_slug: Some("nanchang"),
    },
    MetroCitySpec {
        code: "1301",
        pinyin: "shijiazhuang",
        name: "石家庄",
        community_slug: Some("shijiazhuang"),
    },
    MetroCitySpec {
        code: "3701",
        pinyin: "jinan",
        name: "济南",
        community_slug: Some("jinan"),
    },
    MetroCitySpec {
        code: "1401",
        pinyin: "taiyuan",
        name: "太原",
        community_slug: None,
    },
    MetroCitySpec {
        code: "1501",
        pinyin: "huhehaote",
        name: "呼和浩特",
        community_slug: None,
    },
    MetroCitySpec {
        code: "6201",
        pinyin: "lanzhou",
        name: "兰州",
        community_slug: None,
    },
    MetroCitySpec {
        code: "6501",
        pinyin: "wulumuqi",
        name: "乌鲁木齐",
        community_slug: None,
    },
    MetroCitySpec {
        code: "4419",
        pinyin: "dongguan",
        name: "东莞",
        community_slug: None,
    },
    MetroCitySpec {
        code: "4406",
        pinyin: "foshan",
        name: "佛山",
        community_slug: Some("foshan"),
    },
    MetroCitySpec {
        code: "3303",
        pinyin: "wenzhou",
        name: "温州",
        community_slug: None,
    },
    MetroCitySpec {
        code: "3203",
        pinyin: "xuzhou",
        name: "徐州",
        community_slug: None,
    },
    MetroCitySpec {
        code: "3204",
        pinyin: "changzhou",
        name: "常州",
        community_slug: None,
    },
    MetroCitySpec {
        code: "3306",
        pinyin: "shaoxing",
        name: "绍兴",
        community_slug: None,
    },
    MetroCitySpec {
        code: "4103",
        pinyin: "luoyang",
        name: "洛阳",
        community_slug: None,
    },
    MetroCitySpec {
        code: "3402",
        pinyin: "wuhu",
        name: "芜湖",
        community_slug: None,
    },
    MetroCitySpec {
        code: "3206",
        pinyin: "nantong",
        name: "南通",
        community_slug: None,
    },
    MetroCitySpec {
        code: "3310",
        pinyin: "taizhou",
        name: "台州",
        community_slug: None,
    },
    MetroCitySpec {
        code: "3307",
        pinyin: "jinhua",
        name: "金华",
        community_slug: None,
    },
];

fn find_city(code: &str) -> Option<&'static MetroCitySpec> {
    CITIES.iter().find(|c| c.code == code)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetroStation {
    pub name: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub transfer: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetroLine {
    pub name: String,
    pub color: String,
    pub stations: Vec<MetroStation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetroMapPayload {
    pub city_code: String,
    pub city_name: String,
    pub lines: Vec<MetroLine>,
}

#[derive(Serialize)]
pub struct MetroCityItem {
    code: String,
    name: String,
    cached: bool,
    source: String,
    updated_at: String,
}

#[derive(Serialize)]
pub struct MetroMapResponse {
    ok: bool,
    source: String,
    updated_at: String,
    warning: String,
    map: MetroMapPayload,
}

#[derive(Default, Deserialize)]
pub struct MetroMapQuery {
    #[serde(default)]
    refresh: i32,
}

fn normalize_hex_color(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('#');
    if (trimmed.len() == 6 || trimmed.len() == 3) && trimmed.chars().all(|c| c.is_ascii_hexdigit())
    {
        format!("#{trimmed}")
    } else {
        "#3b82f6".into()
    }
}

fn parse_xy_pair(raw: &str) -> Option<(f64, f64)> {
    let mut parts = raw
        .trim()
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty());
    let x = parts.next()?.parse::<f64>().ok()?;
    let y = parts.next()?.parse::<f64>().ok()?;
    if x.is_finite() && y.is_finite() {
        Some((x, y))
    } else {
        None
    }
}

fn parse_amap_json(value: &Value, city_code: &str, default_name: &str) -> Option<MetroMapPayload> {
    let lines_arr = value.get("l")?.as_array()?;
    let city_name = value
        .get("s")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches("地铁").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_name.to_string());
    let mut lines = Vec::new();
    for line_val in lines_arr {
        let name = line_val
            .get("ln")
            .or_else(|| line_val.get("kn"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let color = normalize_hex_color(
            line_val
                .get("cl")
                .and_then(Value::as_str)
                .unwrap_or("3b82f6"),
        );
        let Some(st_arr) = line_val.get("st").and_then(Value::as_array) else {
            continue;
        };
        let mut stations = Vec::new();
        for st in st_arr {
            let st_name = st.get("n").and_then(Value::as_str).unwrap_or("").trim();
            if st_name.is_empty() {
                continue;
            }
            let Some((x, y)) = st.get("p").and_then(Value::as_str).and_then(parse_xy_pair) else {
                continue;
            };
            let transfer = st.get("t").and_then(Value::as_str) == Some("1");
            stations.push(MetroStation {
                name: st_name.to_string(),
                x,
                y,
                transfer,
            });
        }
        if !stations.is_empty() {
            lines.push(MetroLine {
                name: if name.is_empty() {
                    format!("线路 {}", lines.len() + 1)
                } else {
                    name
                },
                color,
                stations,
            });
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(MetroMapPayload {
        city_code: city_code.to_string(),
        city_name,
        lines,
    })
}

fn first_non_empty_name(inner: &Value) -> Option<String> {
    let names = inner.get("names")?.as_array()?;
    names
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.replace('\n', "").trim().to_string())
        .find(|s| !s.is_empty())
}

fn extract_rmp_station_name(attrs: &Value) -> Option<String> {
    if let Some(node_type) = attrs.get("type").and_then(Value::as_str) {
        if let Some(inner) = attrs.get(node_type) {
            if let Some(name) = first_non_empty_name(inner) {
                return Some(name);
            }
        }
    }
    if let Some(map) = attrs.as_object() {
        for (key, val) in map {
            if key == "type" || key == "x" || key == "y" || key == "zIndex" {
                continue;
            }
            if let Some(name) = first_non_empty_name(val) {
                return Some(name);
            }
        }
    }
    None
}

fn extract_rmp_edge_color(attrs: &Value) -> String {
    let style = attrs.get("style").and_then(Value::as_str).unwrap_or("");
    if let Some(color_arr) = attrs
        .get(style)
        .and_then(|s| s.get("color"))
        .and_then(Value::as_array)
    {
        for item in color_arr {
            if let Some(hex) = item.as_str() {
                if hex.starts_with('#') && (hex.len() == 4 || hex.len() == 7) {
                    return normalize_hex_color(hex);
                }
            }
        }
    }
    "#3b82f6".into()
}

fn parse_rmp_json(value: &Value, city_code: &str, default_name: &str) -> Option<MetroMapPayload> {
    let graph = value.get("graph")?;
    let nodes = graph.get("nodes")?.as_array()?;
    let edges = graph.get("edges")?.as_array()?;

    let mut stations_by_key: HashMap<String, MetroStation> = HashMap::new();
    let mut coords_by_key: HashMap<String, (f64, f64)> = HashMap::new();
    for node in nodes {
        let Some(key) = node.get("key").and_then(Value::as_str) else {
            continue;
        };
        let Some(attrs) = node.get("attributes") else {
            continue;
        };
        let (Some(x), Some(y)) = (
            attrs.get("x").and_then(Value::as_f64),
            attrs.get("y").and_then(Value::as_f64),
        ) else {
            continue;
        };
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        coords_by_key.insert(key.to_string(), (x, y));
        if let Some(name) = extract_rmp_station_name(attrs) {
            let transfer = attrs
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains("int"));
            stations_by_key.insert(
                key.to_string(),
                MetroStation {
                    name,
                    x,
                    y,
                    transfer,
                },
            );
        }
    }
    if stations_by_key.is_empty() {
        return None;
    }

    let mut lines = Vec::new();
    let mut color_count: HashMap<String, usize> = HashMap::new();
    for edge in edges {
        let (Some(src), Some(dst)) = (
            edge.get("source").and_then(Value::as_str),
            edge.get("target").and_then(Value::as_str),
        ) else {
            continue;
        };
        let color = edge
            .get("attributes")
            .map(extract_rmp_edge_color)
            .unwrap_or_else(|| "#3b82f6".into());
        let s1 = stations_by_key.get(src).cloned().or_else(|| {
            coords_by_key.get(src).map(|&(x, y)| MetroStation {
                name: String::new(),
                x,
                y,
                transfer: false,
            })
        });
        let s2 = stations_by_key.get(dst).cloned().or_else(|| {
            coords_by_key.get(dst).map(|&(x, y)| MetroStation {
                name: String::new(),
                x,
                y,
                transfer: false,
            })
        });
        if let (Some(a), Some(b)) = (s1, s2) {
            let idx = color_count.entry(color.clone()).or_insert(0);
            *idx += 1;
            lines.push(MetroLine {
                name: format!("线路 {}", lines.len() + 1),
                color,
                stations: vec![a, b],
            });
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(MetroMapPayload {
        city_code: city_code.to_string(),
        city_name: default_name.to_string(),
        lines,
    })
}

fn parse_normalized_json(
    value: &Value,
    city_code: &str,
    default_name: &str,
) -> Option<MetroMapPayload> {
    let lines_arr = value.get("lines")?.as_array()?;
    let city_name = value
        .get("city_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_name)
        .to_string();
    let mut lines = Vec::new();
    for line_val in lines_arr {
        let name = line_val
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let color = normalize_hex_color(
            line_val
                .get("color")
                .and_then(Value::as_str)
                .unwrap_or("#3b82f6"),
        );
        let Some(st_arr) = line_val.get("stations").and_then(Value::as_array) else {
            continue;
        };
        let mut stations = Vec::new();
        for st in st_arr {
            let st_name = st
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let (Some(x), Some(y)) = (
                st.get("x").and_then(Value::as_f64),
                st.get("y").and_then(Value::as_f64),
            ) else {
                continue;
            };
            if !x.is_finite() || !y.is_finite() {
                continue;
            }
            let transfer = st.get("transfer").and_then(Value::as_bool).unwrap_or(false);
            stations.push(MetroStation {
                name: st_name,
                x,
                y,
                transfer,
            });
        }
        if !stations.is_empty() {
            lines.push(MetroLine {
                name: if name.is_empty() {
                    format!("线路 {}", lines.len() + 1)
                } else {
                    name
                },
                color,
                stations,
            });
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(MetroMapPayload {
        city_code: city_code.to_string(),
        city_name,
        lines,
    })
}

pub(crate) fn parse_metro_json(
    raw: &[u8],
    city_code: &str,
    default_name: &str,
) -> Result<MetroMapPayload, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|_| "JSON 格式无效，请检查文件内容".to_string())?;
    let parsed = parse_amap_json(&value, city_code, default_name)
        .or_else(|| parse_normalized_json(&value, city_code, default_name))
        .or_else(|| parse_rmp_json(&value, city_code, default_name))
        .ok_or_else(|| {
            "无法识别该地铁图 JSON；支持高德地铁 JSON、Rail Map Painter (RMP) JSON 或标准 lines/stations JSON".to_string()
        })?;
    let named_stations = parsed
        .lines
        .iter()
        .flat_map(|l| l.stations.iter())
        .filter(|s| !s.name.is_empty())
        .count();
    if named_stations == 0 {
        return Err("地铁图 JSON 中未找到有效站点".into());
    }
    Ok(parsed)
}

async fn save_cached_map(
    state: &AppState,
    payload: &MetroMapPayload,
    source: &str,
) -> HandlerResult<chrono::DateTime<Utc>> {
    let now = Utc::now();
    let json_text = serde_json::to_string(payload).map_err(err500)?;
    if let Some(existing) = metro_map::Entity::find_by_id(payload.city_code.clone())
        .one(&state.db)
        .await
        .map_err(err500)?
    {
        let mut active: metro_map::ActiveModel = existing.into();
        active.city_name = Set(payload.city_name.clone());
        active.source = Set(source.to_string());
        active.payload = Set(json_text);
        active.updated_at = Set(now);
        active.update(&state.db).await.map_err(err500)?;
    } else {
        metro_map::ActiveModel {
            city_code: Set(payload.city_code.clone()),
            city_name: Set(payload.city_name.clone()),
            source: Set(source.to_string()),
            payload: Set(json_text),
            updated_at: Set(now),
        }
        .insert(&state.db)
        .await
        .map_err(err500)?;
    }
    Ok(now)
}

async fn fetch_from_amap(
    state: &AppState,
    city: &MetroCitySpec,
) -> Result<MetroMapPayload, String> {
    let url = format!(
        "https://map.amap.com/service/subway?srhdata={}_drw_{}.json",
        city.code, city.pinyin
    );
    let response = state
        .fx_client
        .get(&url)
        .header(header::REFERER, "https://map.amap.com/subway/index.html")
        .send()
        .await
        .map_err(|e| format!("高德源请求失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!("高德源返回 HTTP {}", response.status()));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("读取高德响应失败：{e}"))?;
    parse_metro_json(&bytes, city.code, city.name)
}

async fn fetch_from_community(
    state: &AppState,
    city: &MetroCitySpec,
) -> Result<MetroMapPayload, String> {
    let Some(slug) = city.community_slug else {
        return Err("社区图库暂未收录该城市".into());
    };
    let url = format!(
        "https://raw.githubusercontent.com/railmapgen/rmp-gallery/main/public/resources/real_world/{slug}.json"
    );
    let response = state
        .fx_client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("社区源请求失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!("社区源返回 HTTP {}", response.status()));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("读取社区源响应失败：{e}"))?;
    parse_metro_json(&bytes, city.code, city.name)
}

pub async fn cities(State(state): State<AppState>) -> HandlerResult<Json<Vec<MetroCityItem>>> {
    let cached: HashMap<String, metro_map::Model> = metro_map::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|row| (row.city_code.clone(), row))
        .collect();
    let list = CITIES
        .iter()
        .map(|city| {
            let hit = cached.get(city.code);
            MetroCityItem {
                code: city.code.to_string(),
                name: city.name.to_string(),
                cached: hit.is_some(),
                source: hit.map(|m| m.source.clone()).unwrap_or_default(),
                updated_at: hit
                    .map(|m| m.updated_at.format("%Y-%m-%d %H:%M UTC").to_string())
                    .unwrap_or_default(),
            }
        })
        .collect();
    Ok(Json(list))
}

pub async fn get_map(
    State(state): State<AppState>,
    Path(city_code): Path<String>,
    Query(query): Query<MetroMapQuery>,
) -> HandlerResult<Json<MetroMapResponse>> {
    let city = find_city(city_code.trim())
        .ok_or_else(|| (StatusCode::NOT_FOUND, "不支持的城市代码".into()))?;
    let cached = metro_map::Entity::find_by_id(city.code.to_string())
        .one(&state.db)
        .await
        .map_err(err500)?;

    if query.refresh != 1 {
        if let Some(row) = cached.as_ref() {
            if let Ok(map) = serde_json::from_str::<MetroMapPayload>(&row.payload) {
                return Ok(Json(MetroMapResponse {
                    ok: true,
                    source: row.source.clone(),
                    updated_at: row.updated_at.format("%Y-%m-%d %H:%M UTC").to_string(),
                    warning: String::new(),
                    map,
                }));
            }
        }
    }

    match fetch_from_amap(&state, city).await {
        Ok(map) => {
            let now = save_cached_map(&state, &map, "amap").await?;
            return Ok(Json(MetroMapResponse {
                ok: true,
                source: "amap".into(),
                updated_at: now.format("%Y-%m-%d %H:%M UTC").to_string(),
                warning: String::new(),
                map,
            }));
        }
        Err(amap_err) => match fetch_from_community(&state, city).await {
            Ok(map) => {
                let now = save_cached_map(&state, &map, "community").await?;
                return Ok(Json(MetroMapResponse {
                    ok: true,
                    source: "community".into(),
                    updated_at: now.format("%Y-%m-%d %H:%M UTC").to_string(),
                    warning: format!("高德源暂不可用（{amap_err}），已自动回退到开源社区地铁图。"),
                    map,
                }));
            }
            Err(community_err) => {
                if let Some(row) = cached {
                    if let Ok(map) = serde_json::from_str::<MetroMapPayload>(&row.payload) {
                        return Ok(Json(MetroMapResponse {
                            ok: true,
                            source: row.source,
                            updated_at: row.updated_at.format("%Y-%m-%d %H:%M UTC").to_string(),
                            warning: format!(
                                "在线更新失败（高德：{amap_err}；社区：{community_err}），已继续使用本地缓存；你也可以手动上传 JSON 文件更新。"
                            ),
                            map,
                        }));
                    }
                }
                Err((
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "无法获取「{}」地铁图（高德源与社区源均失败），你可以点击「上传 JSON」手动导入高德或 Rail Map Painter 地铁图文件。",
                        city.name
                    ),
                ))
            }
        },
    }
}

pub async fn upload_map(
    State(state): State<AppState>,
    Path(city_code): Path<String>,
    body: Bytes,
) -> HandlerResult<Json<MetroMapResponse>> {
    let city = find_city(city_code.trim())
        .ok_or_else(|| (StatusCode::NOT_FOUND, "不支持的城市代码".into()))?;
    if body.is_empty() {
        return Err(bad_request("上传的 JSON 内容不能为空"));
    }
    let map = parse_metro_json(&body, city.code, city.name).map_err(|e| bad_request(&e))?;
    let now = save_cached_map(&state, &map, "upload").await?;
    Ok(Json(MetroMapResponse {
        ok: true,
        source: "upload".into(),
        updated_at: now.format("%Y-%m-%d %H:%M UTC").to_string(),
        warning: String::new(),
        map,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_amap_rmp_and_normalized_metro_formats() {
        let amap = r##"{
            "s": "哈尔滨地铁",
            "l": [
                {
                    "ln": "1号线",
                    "cl": "c23a30",
                    "st": [
                        {"n": "长庆", "p": "100 200", "t": "0"},
                        {"n": "农科院农大", "p": "300 200", "t": "1"}
                    ]
                }
            ]
        }"##
        .as_bytes();
        let parsed = parse_metro_json(amap, "2301", "哈尔滨").unwrap();
        assert_eq!(parsed.city_name, "哈尔滨");
        assert_eq!(parsed.lines.len(), 1);
        assert_eq!(parsed.lines[0].color, "#c23a30");
        assert_eq!(parsed.lines[0].stations.len(), 2);
        assert_eq!(parsed.lines[0].stations[0].name, "长庆");
        assert!(parsed.lines[0].stations[1].transfer);

        let rmp = r##"{
            "graph": {
                "nodes": [
                    {"key": "stn_a", "attributes": {"x": 10.0, "y": 20.0, "type": "mtr", "mtr": {"names": ["中環", "Central"]}}},
                    {"key": "stn_b", "attributes": {"x": 80.0, "y": 20.0, "type": "mtr-int", "mtr": {"names": ["金鐘", "Admiralty"]}}}
                ],
                "edges": [
                    {"source": "stn_a", "target": "stn_b", "attributes": {"style": "single-color", "single-color": {"color": ["hongkong", "twl", "#e2231a", "#fff"]}}}
                ]
            }
        }"##
        .as_bytes();
        let parsed_rmp = parse_metro_json(rmp, "8100", "香港").unwrap();
        assert_eq!(parsed_rmp.lines.len(), 1);
        assert_eq!(parsed_rmp.lines[0].color, "#e2231a");
        assert_eq!(parsed_rmp.lines[0].stations[0].name, "中環");
        assert_eq!(parsed_rmp.lines[0].stations[1].name, "金鐘");

        let norm = r##"{
            "city_name": "测试城",
            "lines": [
                {"name": "2号线", "color": "#009944", "stations": [{"name": "东站", "x": 1, "y": 2}]}
            ]
        }"##
        .as_bytes();
        let parsed_norm = parse_metro_json(norm, "1100", "北京").unwrap();
        assert_eq!(parsed_norm.city_name, "测试城");
        assert_eq!(parsed_norm.lines[0].stations[0].name, "东站");
    }
}
