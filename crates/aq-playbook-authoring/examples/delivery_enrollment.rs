//! Check or stage the delivery opt-in upgrade. Does not activate a playbook.
use aq_playbook_authoring::complete::enrollment;
use sqlx::PgPool;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (expected, stage) = match args.as_slice() {
        [flag, expected] if flag=="--plan" => (expected,None),
        [flag, expected, reviewed, owner] if flag=="--stage" => (expected,Some((reviewed.as_str(),owner.parse()?))),
        _ => return Err("Usage: delivery_enrollment --plan ACTIVE_DIGEST | --stage ACTIVE_DIGEST REVIEWED_DIGEST OWNER_UUID".into()),
    };
    let pool = PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
    println!("{}", enrollment::prepare(&pool, expected, stage).await?);
    Ok(())
}
