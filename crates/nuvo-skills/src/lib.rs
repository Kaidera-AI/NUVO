// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Pinned skill-file lifecycle port.

pub trait SkillFiles {
    type LoadedSkill;
    type Error;

    fn load(&mut self, slug: &str) -> Result<Self::LoadedSkill, Self::Error>;
    fn drop_skill(&mut self, skill: Self::LoadedSkill) -> Result<(), Self::Error>;
}
