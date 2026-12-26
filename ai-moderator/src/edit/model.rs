use std::sync::Arc;

use std::collections::HashMap;
use tearbot_common::utils::ai::Model;
use tearbot_common::{
    teloxide::prelude::{ChatId, UserId},
    tgbot::TgCallbackContext,
    utils::chat::check_admin_permission_in_chat,
};

use crate::{AiModeratorBotConfig, moderator};

pub async fn handle_rotate_model_button(
    ctx: &mut TgCallbackContext<'_>,
    target_chat_id: ChatId,
    bot_configs: &Arc<HashMap<UserId, AiModeratorBotConfig>>,
) -> Result<(), anyhow::Error> {
    if !check_admin_permission_in_chat(ctx.bot(), target_chat_id, ctx.user_id()).await {
        return Ok(());
    }
    if let Some(bot_config) = bot_configs.get(&ctx.bot().id()) {
        let mut chat_config =
            (bot_config.chat_configs.get(&target_chat_id).await).unwrap_or_default();
        chat_config.model = match chat_config.model {
            Model::GptLuna => Model::GptTerra,
            Model::GptTerra => Model::GptSol,
            Model::GptSol => Model::ClaudeOpus,
            Model::ClaudeOpus => Model::ClaudeSonnet,
            Model::ClaudeSonnet => Model::ClaudeHaiku,
            Model::ClaudeHaiku => Model::GptLuna,
        };
        bot_config
            .chat_configs
            .insert_or_update(target_chat_id, chat_config)
            .await?;
    }
    moderator::open_ai(ctx, target_chat_id, bot_configs).await?;
    Ok(())
}
