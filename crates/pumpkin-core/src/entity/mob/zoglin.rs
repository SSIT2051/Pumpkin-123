use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pumpkin_data::BlockState;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::{EntityStatus, EntityType};
use pumpkin_data::environment_attribute::Activity;
use pumpkin_data::sound::Sound;
use pumpkin_data::tracked_data;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::bedrock::server::ActorEventID;
use pumpkin_util::math::position::BlockPos;
use rand::RngExt;

use crate::entity::ai::brain::{
    Brain, BrainProvider, BrainTick,
    activity::ActivityData,
    behavior::{
        DoNothing, LookAtTargetSink, MoveToTargetSink, Timed, melee_attack, random_stroll, run_one,
        set_entity_look_target_sometimes,
        set_walk_target_from_attack_target_if_target_out_of_reach,
        set_walk_target_from_look_target, start_attacking, stop_attacking_if_target_invalid, utils,
    },
    memory::{PackedMemories, types},
    sensing::{SensorType, is_entity_attackable},
};
use crate::entity::{
    Entity, EntityBase,
    mob::{Mob, MobEntity, MobMetadata, hoglin},
};
use crate::plugin::api::events::entity::entity_target::TargetReason;
use crate::world::World;

const ATTACK_INTERVAL: i32 = 40;
const BABY_ATTACK_INTERVAL: i32 = 15;
const ATTACK_DURATION: i32 = 200;
const TARGET_SWITCH_DISTANCE: f64 = 4.0;
const SPEED_MULTIPLIER_WHEN_IDLING: f32 = 0.4;

pub struct ZoglinEntity {
    pub mob_entity: MobEntity,
    pub is_baby: AtomicBool,
}

impl ZoglinEntity {
    pub const XP_REWARD: u32 = 5;
    const BABY_ATTACK_DAMAGE: f64 = 0.5;

    pub fn new(entity: Entity) -> Arc<Self> {
        let mut mob_entity = MobEntity::new(entity);
        mob_entity.use_brain_attack_target = true;
        {
            let mut attributes = mob_entity
                .living_entity
                .attributes
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(health) = attributes.get_mut(&Attributes::MAX_HEALTH.id) {
                health.base_value = 40.0;
                health.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(speed) = attributes.get_mut(&Attributes::MOVEMENT_SPEED.id) {
                speed.base_value = 0.3;
                speed.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(knockback_res) = attributes.get_mut(&Attributes::KNOCKBACK_RESISTANCE.id) {
                knockback_res.base_value = 0.6;
                knockback_res.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(attack_kb) = attributes.get_mut(&Attributes::ATTACK_KNOCKBACK.id) {
                attack_kb.base_value = 1.0;
                attack_kb.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(damage) = attributes.get_mut(&Attributes::ATTACK_DAMAGE.id) {
                damage.base_value = 6.0;
                damage.dirty.store(true, Ordering::Relaxed);
            }
        }
        mob_entity.living_entity.health.store(40.0);

        Arc::new(Self {
            mob_entity,
            is_baby: AtomicBool::new(false),
        })
    }

    #[must_use]
    pub fn is_baby(&self) -> bool {
        self.is_baby.load(Ordering::Relaxed)
    }

    /// Vanilla `Zoglin.setBaby`; growing up keeps the lowered attack damage, as in vanilla.
    pub fn set_baby(&self, baby: bool) {
        self.mob_entity
            .set_baby_flag(&self.is_baby, tracked_data::zoglin::DATA_BABY_ID, baby);
        if baby {
            self.mob_entity
                .living_entity
                .set_attribute_base(&Attributes::ATTACK_DAMAGE, Self::BABY_ATTACK_DAMAGE);
        }
    }

    /// Vanilla `Zoglin.updateActivity`.
    fn update_activity(&self) {
        let (entered_fight, has_target) = self.mob_entity.with_brain(self, |brain| {
            let old = brain.get_active_non_core_activity();
            brain.set_active_activity_to_first_valid(&[Activity::Fight, Activity::Idle]);
            let new = brain.get_active_non_core_activity();
            (
                new == Some(Activity::Fight) && old != Some(Activity::Fight),
                brain.has_memory_value(types::ATTACK_TARGET.id()),
            )
        });
        if entered_fight {
            self.play_angry_sound();
        }
        self.mob_entity.set_attacking(has_target);
    }

    fn play_angry_sound(&self) {
        self.make_sound(Sound::EntityZoglinAngry);
    }
}

fn activities(_mob: &dyn Mob) -> Vec<ActivityData> {
    vec![core_activity(), idle_activity(), fight_activity()]
}

fn core_activity() -> ActivityData {
    ActivityData::with_priority_start(
        Activity::Core,
        0,
        vec![
            Box::new(Timed::new(LookAtTargetSink::new(45, 90))),
            Box::new(Timed::new(MoveToTargetSink::default())),
        ],
    )
}

fn idle_activity() -> ActivityData {
    ActivityData::with_priority_start(
        Activity::Idle,
        10,
        vec![
            Box::new(start_attacking::create_with_reason(
                |_| true,
                find_nearest_valid_attack_target,
                |_| TargetReason::ClosestEntity,
            )),
            Box::new(set_entity_look_target_sometimes::create(8.0, 30, 60)),
            Box::new(run_one(vec![
                (
                    Box::new(random_stroll::stroll(SPEED_MULTIPLIER_WHEN_IDLING)),
                    2,
                ),
                (
                    Box::new(set_walk_target_from_look_target::create(
                        SPEED_MULTIPLIER_WHEN_IDLING,
                        3,
                    )),
                    2,
                ),
                (Box::new(DoNothing::new(30, 60)), 1),
            ])),
        ],
    )
}

fn fight_activity() -> ActivityData {
    ActivityData::with_gate_memory(
        Activity::Fight,
        10,
        vec![
            Box::new(set_walk_target_from_attack_target_if_target_out_of_reach::create(|_| 1.0)),
            Box::new(melee_attack::create_with(
                |mob| !is_baby(mob),
                ATTACK_INTERVAL,
            )),
            Box::new(melee_attack::create_with(is_baby, BABY_ATTACK_INTERVAL)),
            Box::new(stop_attacking_if_target_invalid::create_with_target_events(
                |_, _| false,
                |_, _| {},
            )),
        ],
        types::ATTACK_TARGET.id(),
    )
}

fn is_baby(mob: &dyn Mob) -> bool {
    mob.get_mob_entity().living_entity.is_baby()
}

fn find_nearest_valid_attack_target(tick: &BrainTick<'_>) -> Option<Arc<dyn EntityBase>> {
    let visible = tick.state.get(types::NEAREST_VISIBLE_LIVING_ENTITIES)?;
    let ctx = tick.visibility();
    visible.find_closest(&ctx, |target| {
        let entity_type = target.get_entity().entity_type;
        entity_type != &EntityType::ZOGLIN
            && entity_type != &EntityType::CREEPER
            && is_entity_attackable(&ctx, target.as_ref())
    })
}

impl Mob for ZoglinEntity {
    fn can_be_leashed(&self) -> bool {
        true
    }

    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.play_entity_sound(Sound::EntityZoglinStep, 0.15, 1.0);
    }

    fn mob_metadata(&self) -> Option<MobMetadata> {
        self.is_baby().then(|| MobMetadata::new().baby(true))
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        _reason: crate::entity::mob::spawn::EntitySpawnReason,
        group_data: Option<crate::entity::mob::spawn::SpawnGroupData>,
    ) -> Option<crate::entity::mob::spawn::SpawnGroupData> {
        if self.get_random().random::<f32>() < 0.2 {
            self.set_baby(true);
        }
        self.default_finalize_spawn(world, group_data)
    }

    fn spawn_as_baby(&self) -> bool {
        self.set_baby(true);
        true
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("IsBaby", self.is_baby());
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        self.set_baby(nbt.get_bool("IsBaby").unwrap_or(false));
    }

    fn make_brain(&self, packed: &PackedMemories) -> Brain {
        BrainProvider {
            memory_types: &[],
            sensor_types: &[
                SensorType::NearestLivingEntities,
                SensorType::NearestPlayers,
            ],
            activities,
        }
        .make_brain(self, packed)
    }

    fn custom_server_ai_step(&self, _caller: &dyn EntityBase) {
        self.mob_entity.tick_brain(self);
        self.update_activity();
    }

    fn get_ambient_sound(&self) -> Option<Sound> {
        let angry = self.mob_entity.with_brain(self, |brain| {
            brain.has_memory_value(types::ATTACK_TARGET.id())
        });
        Some(if angry {
            Sound::EntityZoglinAngry
        } else {
            Sound::EntityZoglinAmbient
        })
    }

    fn do_hurt_target(&self, target: &dyn EntityBase) -> bool {
        if target.get_living_entity().is_none() {
            return false;
        }
        let entity = self.get_entity();
        entity.world.load().send_entity_status(
            entity,
            EntityStatus::StartAttacking,
            ActorEventID::StartAttacking,
        );
        self.make_sound(Sound::EntityZoglinAttack);
        hoglin::hurt_and_throw_target(self, target)
    }

    fn blocked_by_item(&self, defender: &dyn EntityBase) {
        if !self.is_baby() {
            hoglin::throw_target(self, defender);
        }
    }

    fn on_damage_with_context(
        &self,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        self.on_damage(damage_type, source);
        if let Some(attacker) = cause.or(source)
            && attacker.get_living_entity().is_some()
            && self.can_attack(attacker)
        {
            let not_further = self.mob_entity.with_brain(self, |brain| {
                !utils::is_other_target_much_further_away_than_current_attack_target(
                    brain,
                    self,
                    attacker,
                    TARGET_SWITCH_DISTANCE,
                )
            });
            if not_further {
                let world = self.get_entity().world.load();
                if let Some(attacker) = world.get_entity_by_id(attacker.get_entity().entity_id) {
                    self.set_mob_target(Some(attacker), TargetReason::TargetAttackedEntity);
                }
            }
        }
        true
    }

    fn apply_mob_target(&self, target: Option<Arc<dyn EntityBase>>) {
        if self.get_entity().is_removed() {
            return;
        }
        self.mob_entity.with_brain(self, |brain| {
            if let Some(target) = target {
                brain.erase(types::CANT_REACH_WALK_TARGET_SINCE.id());
                brain.set_with_expiry(types::ATTACK_TARGET, target, i64::from(ATTACK_DURATION));
            } else {
                brain.erase(types::ATTACK_TARGET.id());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::math::vector3::Vector3;

    use super::*;
    use crate::entity::ai::test_support::server;
    use crate::entity::passive::cow::CowEntity;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn zoglin(world: &Arc<World>, x: f64) -> Arc<ZoglinEntity> {
        ZoglinEntity::new(Entity::new(
            world.clone(),
            Vector3::new(x, 64.0, 0.0),
            &EntityType::ZOGLIN,
        ))
    }

    fn cow(world: &Arc<World>, x: f64) -> Arc<CowEntity> {
        CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(x, 64.0, 0.0),
            &EntityType::COW,
        ))
    }

    #[tokio::test]
    async fn activity_follows_the_attack_target() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let cow = cow(&world, 1.0);

        zoglin.mob_entity.with_brain(zoglin.as_ref(), |brain| {
            brain.set(types::ATTACK_TARGET, cow as Arc<dyn EntityBase>);
        });
        zoglin.update_activity();
        assert_eq!(
            zoglin.mob_entity.with_brain(zoglin.as_ref(), |brain| brain
                .get_active_non_core_activity()),
            Some(Activity::Fight)
        );
        assert!(zoglin.mob_entity.is_attacking());

        zoglin.mob_entity.with_brain(zoglin.as_ref(), |brain| {
            brain.erase(types::ATTACK_TARGET.id());
        });
        zoglin.update_activity();
        assert_eq!(
            zoglin.mob_entity.with_brain(zoglin.as_ref(), |brain| brain
                .get_active_non_core_activity()),
            Some(Activity::Idle)
        );
        assert!(!zoglin.mob_entity.is_attacking());
        Ok(())
    }

    #[tokio::test]
    async fn a_baby_deals_its_base_damage_without_throwing() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        zoglin.set_baby(true);
        let cow = cow(&world, 1.0);
        world.add_entity_silent(zoglin.clone());
        world.add_entity_silent(cow.clone());

        let before = cow.mob_entity.living_entity.health.load();
        assert!(hoglin::hurt_and_throw_target(zoglin.as_ref(), cow.as_ref()));
        let dealt = before - cow.mob_entity.living_entity.health.load();
        assert!((dealt - 0.5).abs() < 1e-6);
        // Only the hit's default knockback: no extra vertical push from a throw.
        assert_eq!(cow.get_entity().velocity.load().y, 0.0);
        Ok(())
    }

    #[tokio::test]
    async fn a_throw_pushes_away_from_the_attacker() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let cow = cow(&world, 1.0);
        world.add_entity_silent(zoglin.clone());
        world.add_entity_silent(cow.clone());

        // Vanilla rotates the push by at most ten degrees off the line to the target.
        for _ in 0..64 {
            cow.get_entity().set_velocity(Vector3::new(0.0, 0.0, 0.0));
            hoglin::throw_target(zoglin.as_ref(), cow.as_ref());
            let push = cow.get_entity().velocity.load();
            let angle = push.z.atan2(push.x).abs().to_degrees();
            assert!(angle <= 10.0 + 1.0e-3, "push ({}, {})", push.x, push.z);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_hit_switches_the_target_only_when_the_current_one_is_far_away() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let current = cow(&world, 10.0);
        let attacker = cow(&world, 1.0);
        let far_attacker = cow(&world, 10.0);
        for entity in [&current, &attacker, &far_attacker] {
            world.add_entity_silent(entity.clone());
        }

        zoglin.set_mob_target(Some(current), TargetReason::ClosestEntity);
        zoglin.on_damage_with_context(
            DamageType::MOB_ATTACK,
            Some(attacker.as_ref()),
            Some(attacker.as_ref()),
        );
        assert_eq!(
            zoglin
                .mob_entity
                .get_target()
                .map(|t| t.get_entity().entity_id),
            Some(attacker.get_entity().entity_id)
        );

        zoglin.on_damage_with_context(
            DamageType::MOB_ATTACK,
            Some(far_attacker.as_ref()),
            Some(far_attacker.as_ref()),
        );
        assert_eq!(
            zoglin
                .mob_entity
                .get_target()
                .map(|t| t.get_entity().entity_id),
            Some(attacker.get_entity().entity_id)
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_overlapping_target_is_only_pushed_up() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let cow = cow(&world, 1.0E-6);
        world.add_entity_silent(zoglin.clone());
        world.add_entity_silent(cow.clone());

        hoglin::throw_target(zoglin.as_ref(), cow.as_ref());
        let velocity = cow.get_entity().velocity.load();
        assert_eq!((velocity.x, velocity.z), (0.0, 0.0));
        assert!(velocity.y > 0.0);
        Ok(())
    }

    #[tokio::test]
    async fn the_ambient_sound_is_angry_only_with_a_target() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let cow = cow(&world, 1.0);
        world.add_entity_silent(zoglin.clone());
        world.add_entity_silent(cow.clone());

        assert_eq!(zoglin.get_ambient_sound(), Some(Sound::EntityZoglinAmbient));
        zoglin.set_mob_target(Some(cow), TargetReason::ClosestEntity);
        assert_eq!(zoglin.get_ambient_sound(), Some(Sound::EntityZoglinAngry));
        Ok(())
    }

    #[tokio::test]
    async fn the_brain_sensors_attack_a_nearby_cow() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let cow = cow(&world, 2.0);
        world.add_entity_silent(zoglin.clone());
        world.add_entity_silent(cow.clone());

        // Sensors scan on a random delay, so tick the brain for a few scan intervals.
        for _ in 0..40 {
            zoglin.mob_entity.tick_brain(zoglin.as_ref());
            zoglin.update_activity();
        }

        let target = zoglin.mob_entity.with_brain(zoglin.as_ref(), |brain| {
            brain
                .get(types::ATTACK_TARGET)
                .map(|target| target.get_entity().entity_id)
        });
        assert_eq!(target, Some(cow.get_entity().entity_id));
        assert_eq!(
            zoglin.mob_entity.with_brain(zoglin.as_ref(), |brain| brain
                .get_active_non_core_activity()),
            Some(Activity::Fight)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_fully_resistant_target_is_not_thrown() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let cow = cow(&world, 1.0);
        world.add_entity_silent(zoglin.clone());
        world.add_entity_silent(cow.clone());
        cow.mob_entity
            .living_entity
            .set_attribute_base(&Attributes::KNOCKBACK_RESISTANCE, 1.0);

        hoglin::throw_target(zoglin.as_ref(), cow.as_ref());
        assert_eq!(
            cow.get_entity().velocity.load(),
            Vector3::new(0.0, 0.0, 0.0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_throw_keeps_existing_motion_and_syncs_it() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        let cow = cow(&world, 1.0);
        world.add_entity_silent(zoglin.clone());
        world.add_entity_silent(cow.clone());
        cow.get_entity().set_velocity(Vector3::new(0.0, 2.0, 0.0));

        hoglin::throw_target(zoglin.as_ref(), cow.as_ref());
        let velocity = cow.get_entity().velocity.load();
        assert!(velocity.y >= 2.0, "vertical {}", velocity.y);
        assert!(!cow.get_entity().velocity_changed_since_sent());
        Ok(())
    }

    #[tokio::test]
    async fn an_adult_rolls_damage_and_throws_the_target() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let zoglin = zoglin(&world, 0.0);
        world.add_entity_silent(zoglin.clone());

        let mut dealt = Vec::new();
        for _ in 0..64 {
            let cow = cow(&world, 1.0);
            world.add_entity_silent(cow.clone());
            let before = cow.mob_entity.living_entity.health.load();
            assert!(hoglin::hurt_and_throw_target(zoglin.as_ref(), cow.as_ref()));
            dealt.push(before - cow.mob_entity.living_entity.health.load());
            // The throw adds a vertical push on top of the hit's default knockback.
            assert!(cow.get_entity().velocity.load().y > 0.0);
        }
        // Vanilla rolls attackDamage / 2 + nextInt(attackDamage) = 3..=8, not a flat 6.
        assert!(dealt.iter().any(|&damage| damage < 6.0), "{dealt:?}");
        assert!(dealt.iter().any(|&damage| damage > 6.0), "{dealt:?}");
        Ok(())
    }
}
