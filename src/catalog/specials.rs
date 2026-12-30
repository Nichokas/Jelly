//! Specials that air within a regular season, which episode lists show in their place there.
use super::Browse;
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

type Sql = QueryBuilder<Sqlite>;

/// A special, the season it airs in and its place among the episodes of that season.
#[derive(Clone, sqlx::FromRow)]
pub(super) struct Special {
    id: String,
    season: i64,
    place: i64,
}

/// Finds the specials of a show that air within seasons it has. `season` narrows them to one.
pub(super) async fn prepare(
    db: &SqlitePool,
    query: &mut Browse,
    series: &str,
    season: Option<i64>,
) -> sqlx::Result<()> {
    if season == Some(0) {
        return Ok(());
    }
    // An episode number leaves room before it for the specials that air before that episode.
    query.specials = sqlx::query_as(
        "WITH special AS (SELECT entry.id, entry.series_id,
            details->>'AirsAfterSeasonNumber' after_season,
            details->>'AirsBeforeSeasonNumber' before_season,
            details->>'AirsBeforeEpisodeNumber' before_episode
            FROM entries entry JOIN metadata ON metadata.owner=entry.id
            WHERE entry.kind='Episode' AND entry.series_id=?1 AND entry.season_number=0)
        SELECT id, coalesce(after_season,before_season) season,
            CASE WHEN after_season IS NOT NULL THEN 1<<40 ELSE coalesce(before_episode*2,-1) END place
        FROM special
        WHERE coalesce(after_season,before_season)<>0
            AND (?2 IS NULL OR coalesce(after_season,before_season)=?2)
            AND EXISTS(SELECT 1 FROM entries season WHERE season.series_id=special.series_id
                AND season.kind='Season' AND season.season_number=coalesce(after_season,before_season))
            AND coalesce((SELECT value->>'DisplaySpecialsWithinSeasons' FROM settings
                WHERE key='configuration'),1)
        ORDER BY season, place, id LIMIT 500",
    )
    .bind(series)
    .bind(season)
    .fetch_all(db)
    .await?;
    Ok(())
}

/// The condition that adds the specials to the episodes of a season.
pub(super) fn included(sql: &mut Sql, query: &Browse) {
    if query.specials.is_empty() {
        return;
    }
    sql.push(" OR entry.id IN (");
    let mut ids = sql.separated(",");
    for special in &query.specials {
        ids.push_bind(&special.id);
    }
    sql.push(")");
}

/// The order in which episodes air.
pub(super) fn order<'a>(sql: &'a mut Sql, query: &Browse) -> &'a mut Sql {
    let mut column = |value: fn(&Special) -> i64, other: &str| {
        if query.specials.is_empty() {
            sql.push(other);
        } else {
            sql.push("CASE entry.id");
            for special in &query.specials {
                sql.push(" WHEN ")
                    .push_bind(&special.id)
                    .push(" THEN ")
                    .push_bind(value(special));
            }
            sql.push(" ELSE ").push(other).push(" END");
        }
        sql.push(", ");
    };
    column(|s| s.season, "entry.season_number");
    column(|s| s.place, "entry.episode_number*2+1");
    sql.push("entry.episode_number")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn specials_take_their_place_in_the_season_they_air_in() -> sqlx::Result<()> {
        let db = SqlitePool::connect("sqlite::memory:").await?;
        sqlx::raw_sql(include_str!("../schema.sql"))
            .execute(&db)
            .await?;
        sqlx::raw_sql(
            r#"INSERT INTO entries(parent_id,id,name,search_name,kind,series_id,season_number,episode_number) VALUES
                ('x','show','Show','','Series',NULL,NULL,NULL),
                ('x','s0','Specials','','Season','show',0,NULL), ('x','s1','Season 1','','Season','show',1,NULL),
                ('x','e1','One','','Episode','show',1,1), ('x','e2','Two','','Episode','show',1,2),
                ('x','last','After','','Episode','show',0,1), ('x','O''Brien','Between','','Episode','show',0,2),
                ('x','first','Before','','Episode','show',0,3), ('x','plain','Plain','','Episode','show',0,4),
                ('x','lost','Other season','','Episode','show',0,5);
            INSERT INTO metadata(owner,fingerprint,fallback,summary,details) VALUES
                ('last','','','','{"AirsAfterSeasonNumber":1}'),
                ('O''Brien','','','','{"AirsBeforeSeasonNumber":1,"AirsBeforeEpisodeNumber":2}'),
                ('first','','','','{"AirsBeforeSeasonNumber":1}'),
                ('lost','','','','{"AirsBeforeSeasonNumber":7,"AirsBeforeEpisodeNumber":1}')"#,
        )
        .execute(&db)
        .await?;
        let listed = async |season: Option<i64>| {
            let mut query = Browse::default();
            prepare(&db, &mut query, "show", season).await?;
            let mut sql = Sql::new("SELECT entry.id FROM entries entry WHERE entry.kind='Episode'");
            if let Some(season) = season {
                sql.push(" AND (entry.season_number=").push_bind(season);
                included(&mut sql, &query);
                sql.push(")");
            }
            sql.push(" ORDER BY ");
            order(&mut sql, &query)
                .build_query_scalar::<String>()
                .fetch_all(&db)
                .await
        };
        assert_eq!(
            listed(Some(1)).await?,
            ["first", "e1", "O'Brien", "e2", "last"]
        );
        assert_eq!(
            listed(Some(0)).await?,
            ["last", "O'Brien", "first", "plain", "lost"]
        );
        assert_eq!(
            listed(None).await?,
            ["plain", "lost", "first", "e1", "O'Brien", "e2", "last"]
        );
        sqlx::raw_sql(
            r#"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<501)
            INSERT INTO entries(parent_id,id,name,search_name,kind,series_id,season_number,episode_number)
            SELECT 'x','extra'||i,'Extra','','Episode','show',0,i+5 FROM n;
            INSERT INTO metadata(owner,fingerprint,fallback,summary,details)
            SELECT id,'','','','{"AirsAfterSeasonNumber":1}' FROM entries WHERE id LIKE 'extra%'"#,
        ).execute(&db).await?;
        assert_eq!(listed(Some(1)).await?.len(), 502);
        assert_eq!(listed(Some(0)).await?.len(), 506);
        assert_eq!(listed(None).await?.len(), 508);
        Ok(())
    }
}
