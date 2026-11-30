//! `prt desc` — gera descrição de PR e publica nos targets.
//!
//! Fluxo (espelha `describe_command.dart`):
//! prepare → dry-run? → generate (+rewrite se > 4000) → mostra + copia →
//! confirma criação + reviewers → publica.

use std::io::IsTerminal;
use std::time::Duration;

use tracing::info;

use crate::ai::{self, PrDescription};
use crate::azure::pull_requests::{self, PullRequestCandidate};
use crate::azure::{self, work_items::FunctionalWorkItemContext};
use crate::cli::CliOptions;
use crate::config::{self, Config};
use crate::error::{AppError, Result};
use crate::features::process_profiles::{self, ProfileSelection};
use crate::git::{self, ChangeContext, GitContextFingerprint};

/// Limite das operações Azure acionadas pela recuperação da TUI.
pub const TUI_AZURE_TIMEOUT: Duration = Duration::from_secs(30);

/// Estado da leitura do contexto funcional usado por desc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunctionalContextStatus {
    /// Nenhum Work Item foi resolvido; o fluxo é Git-only.
    NotRequested,
    /// O Work Item foi lido e projetado com sucesso.
    Loaded(FunctionalWorkItemContext),
    /// A leitura falhou; contém somente uma mensagem segura para exibição.
    Unavailable(String),
}

impl FunctionalContextStatus {
    /// Retorna a projeção quando a leitura foi concluída.
    #[must_use]
    pub fn context(&self) -> Option<&FunctionalWorkItemContext> {
        match self {
            Self::Loaded(context) => Some(context),
            Self::NotRequested | Self::Unavailable(_) => None,
        }
    }

    /// Retorna se a TUI precisa de confirmação para seguir Git-only.
    #[must_use]
    pub fn requires_confirmation(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    /// Rótulo seguro para preparação, revisão, logs e receipts.
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::NotRequested => "somente contexto Git (sem Work Item)".to_owned(),
            Self::Loaded(context) => {
                format!("Work Item #{} — {}", context.id, context.title)
            }
            Self::Unavailable(message) => format!("indisponível: {message}"),
        }
    }
}

/// Contexto preparado para geração.
#[derive(Debug, Clone)]
pub struct DescribePrep {
    /// Config resolvida (com overrides CLI).
    pub config: Config,
    /// Contexto Git.
    pub context: ChangeContext,
    /// Targets resolvidos.
    pub targets: Vec<String>,
    /// Work Item (CLI ou branch).
    pub work_item_id: String,
    /// Estado e projeção do contexto funcional.
    pub functional_context: FunctionalContextStatus,
    /// Snapshot bruto do Work Item carregado para reutilização no handoff.
    pub work_item: Option<azure::WorkItem>,
    /// Fingerprint do checkout capturado antes da publicação.
    pub fingerprint: GitContextFingerprint,
    /// Perfil selecionado antes da geração; permanece congelado no handoff.
    pub profile: Option<ProfileSelection>,
    /// PRs concluídos que tornam esta geração uma continuação.
    pub follow_up: Option<FollowUp>,
    /// Prompt de usuário.
    pub prompt: String,
}

/// Continuação de PRs já concluídos da mesma branch.
///
/// Quando presente, diff, log e prompt cobrem somente as mudanças feitas
/// depois de `base_commit`, e não tudo que a branch já entregou.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUp {
    /// Commit a partir do qual as mudanças são descritas.
    pub base_commit: String,
    /// PRs concluídos, um por target.
    pub previous: Vec<ai::PreviousPullRequest>,
}

impl FollowUp {
    /// Rótulo para preparação, logs e saída não interativa.
    #[must_use]
    pub fn display_label(&self) -> String {
        let previous = self
            .previous
            .iter()
            .map(|pr| format!("#{} ({})", pr.id, pr.target))
            .collect::<Vec<_>>()
            .join(", ");
        let short: String = self.base_commit.chars().take(8).collect();
        format!("continuação do PR {previous} · mudanças desde {short}")
    }
}

/// Prepara config + contexto + prompt.
///
/// # Errors
///
/// Retorna erro de Git/config se coleta falhar.
pub async fn prepare(options: &CliOptions) -> Result<DescribePrep> {
    prepare_with_profile(options, None).await
}

/// Prepara `desc` reutilizando uma seleção já decidida pela fronteira de
/// onboarding.
///
/// Quando `profile` é `Some`, a preparação não reconsulta o binding: a mesma
/// seleção permanece válida até a revisão, publicação e eventual handoff.
///
/// # Errors
///
/// Retorna erro de Git/config se coleta falhar ou se a seleção não pertencer ao
/// remote coletado.
pub async fn prepare_with_profile(
    options: &CliOptions,
    selected_profile: Option<ProfileSelection>,
) -> Result<DescribePrep> {
    let mut config = load_config_for_execution(options)?;
    config::apply_cli_overrides(
        &mut config,
        options.provider.as_deref(),
        options.model.as_deref(),
        options.base_url.as_deref(),
        options.api_key.as_deref(),
    );
    let mut context = git::collect_with_base(
        options.source.as_deref(),
        &options.targets,
        options.base.as_deref(),
    )?;
    let profile = match selected_profile {
        Some(profile) => {
            if context.remote.as_ref() != Some(&profile.remote) {
                return Err(AppError::Git {
                    message: "a seleção de perfil não corresponde ao remote local".to_owned(),
                });
            }
            Some(profile)
        }
        None => context
            .remote
            .as_ref()
            .map(|remote| process_profiles::select(&config, remote))
            .transpose()?,
    };
    let targets = git::resolve_targets(&context, &options.targets);
    if options.targets.is_empty() && context.sprint_branch.is_empty() {
        return Err(AppError::Git {
            message: "target sprint solicitado mas nenhuma branch sprint/* encontrada".to_owned(),
        });
    }
    let work_item_id = options
        .work_item
        .as_ref()
        .map_or_else(|| context.work_item_id.clone(), |w| w.as_str().to_owned());
    let (functional_context, work_item) = load_functional_context_with_snapshot(
        context.remote.as_ref(),
        &config.azure_pat,
        &work_item_id,
    )
    .await;
    let follow_up = if options.base.is_some() {
        None
    } else {
        detect_follow_up(&mut context, &config.azure_pat, &targets).await
    };
    let fingerprint =
        git::GitContextFingerprint::capture(&context.branch, &targets).unwrap_or_default();
    let follow_up_section = follow_up.as_ref().map_or_else(String::new, |follow_up| {
        ai::build_follow_up_section(&follow_up.previous)
    });
    let describe_prompt = ai::build_describe_prompt(
        &context.branch,
        &targets,
        &work_item_id,
        functional_context.context(),
        &context.log,
        &context.diff,
    );
    let prompt = format!("{follow_up_section}{describe_prompt}");
    Ok(DescribePrep {
        config,
        context,
        targets,
        work_item_id,
        functional_context,
        work_item,
        fingerprint,
        profile,
        follow_up,
        prompt,
    })
}

/// Detecta um PR de continuação e recorta o contexto Git para ele.
///
/// A detecção é best-effort: sem PAT, sem remote ou com falha do Azure, a
/// geração segue com o contexto completo da branch.
async fn detect_follow_up(
    context: &mut ChangeContext,
    pat: &str,
    targets: &[String],
) -> Option<FollowUp> {
    let remote = context.remote.clone()?;
    let client = azure::client_for_with_timeout(Some(&remote), pat, TUI_AZURE_TIMEOUT).ok()?;
    let previous = completed_pull_requests(&client, &remote, &context.source_ref, targets).await?;
    follow_up_from(context, previous, git::narrow_to_follow_up)
}

/// Busca o PR concluído mais recente de cada target.
///
/// Retorna `None` quando algum target nunca recebeu esta branch: ele precisa
/// da descrição completa, e a mesma descrição é publicada em todos. Targets
/// que só têm um PR ativo não entram na conta, pois não recebem um PR novo.
async fn completed_pull_requests(
    client: &azure::AzureClient,
    remote: &git::RepositoryRemote,
    source_ref: &str,
    targets: &[String],
) -> Option<Vec<pull_requests::CompletedPullRequest>> {
    let mut previous = Vec::new();
    for target in targets {
        let history = pull_requests::pull_request_history(
            client,
            &remote.project,
            &remote.repository,
            source_ref,
            &format!("refs/heads/{target}"),
        )
        .await
        .map_err(|error| {
            info!(target, error = %safe_azure_error(&error), "histórico de PRs indisponível");
        })
        .ok()?;
        match history.last_completed {
            Some(pull_request) => previous.push(pull_request),
            None if history.has_active => {}
            None => return None,
        }
    }
    (!previous.is_empty()).then_some(previous)
}

fn follow_up_from(
    context: &mut ChangeContext,
    previous: Vec<pull_requests::CompletedPullRequest>,
    narrow: impl FnOnce(&mut ChangeContext, &[String]) -> Option<String>,
) -> Option<FollowUp> {
    let merged_commits: Vec<String> = previous
        .iter()
        .map(|pull_request| pull_request.merged_source_commit.clone())
        .collect();
    let base_commit = narrow(context, &merged_commits)?;
    Some(FollowUp {
        base_commit,
        previous: previous
            .into_iter()
            .map(|pull_request| ai::PreviousPullRequest {
                id: pull_request.id,
                target: pull_request.target,
                title: pull_request.title,
                description: pull_request.description,
            })
            .collect(),
    })
}

fn load_config_for_execution(options: &CliOptions) -> Result<Config> {
    if options.output.dry_run || options.output.raw || !std::io::stdout().is_terminal() {
        config::load_config_without_migration()
    } else {
        config::load_config()
    }
}

#[cfg(test)]
async fn load_functional_context(
    remote: Option<&git::RepositoryRemote>,
    pat: &str,
    work_item_id: &str,
) -> FunctionalContextStatus {
    load_functional_context_with_snapshot(remote, pat, work_item_id)
        .await
        .0
}

async fn load_functional_context_with_snapshot(
    remote: Option<&git::RepositoryRemote>,
    pat: &str,
    work_item_id: &str,
) -> (FunctionalContextStatus, Option<azure::WorkItem>) {
    if work_item_id.trim().is_empty() {
        return (FunctionalContextStatus::NotRequested, None);
    }
    let client = match azure::client_for(remote, pat) {
        Ok(client) => client,
        Err(error) => {
            return (
                FunctionalContextStatus::Unavailable(safe_azure_error(&error)),
                None,
            );
        }
    };
    match azure::get_work_item(&client, work_item_id.trim()).await {
        Ok(item) => (
            FunctionalContextStatus::Loaded(FunctionalWorkItemContext::from_work_item(&item)),
            Some(item),
        ),
        Err(error) => (
            FunctionalContextStatus::Unavailable(safe_azure_error(&error)),
            None,
        ),
    }
}

fn safe_azure_error(error: &AppError) -> String {
    match error {
        AppError::Azure { status, .. } if *status == 401 || *status == 403 => format!(
            "Azure DevOps recusou a leitura do Work Item (HTTP {status}); verifique o PAT e a permissão de leitura"
        ),
        AppError::Azure { status, .. } => {
            format!("Azure DevOps não pôde carregar o Work Item (HTTP {status})")
        }
        AppError::Http(_) => {
            "não foi possível comunicar com Azure DevOps; verifique a rede e o PAT".to_owned()
        }
        AppError::Config { .. } => {
            "Azure DevOps não está configurado para carregar o Work Item".to_owned()
        }
        AppError::Git { .. } => "remote Azure DevOps não encontrado".to_owned(),
        _ => "não foi possível carregar o contexto funcional do Work Item".to_owned(),
    }
}

/// Mensagem para modos sem canal seguro de confirmação.
#[must_use]
pub fn non_interactive_functional_context_error(
    status: &FunctionalContextStatus,
) -> Option<AppError> {
    let FunctionalContextStatus::Unavailable(detail) = status else {
        return None;
    };
    Some(AppError::FunctionalContext {
        message: format!(
            "contexto funcional não pôde ser carregado; modo não interativo não permite fallback Git-only: {detail}. Execute em um terminal interativo para confirmar Git-only ou corrija o acesso ao Azure"
        ),
    })
}

/// Gera descrição (com rewrite se exceder 4000).
///
/// # Errors
///
/// Propaga [`AppError::Ai`].
pub async fn generate(prep: &DescribePrep) -> Result<PrDescription> {
    let report = |provider: &str, model: &str| {
        info!(provider, model, "tentando gerar descrição");
    };
    generate_from_prompt(&prep.config, &prep.prompt, &prep.context.branch, report).await
}

/// Gera uma descrição a partir de um prompt já montado.
///
/// Compartilha a validação e a reescrita de limite entre criação e
/// atualização, sem compartilhar seus publishers remotos.
///
/// # Errors
///
/// Propaga [`AppError::Ai`] ou [`AppError::DescriptionTooLong`].
pub async fn generate_from_prompt(
    config: &Config,
    prompt: &str,
    branch: &str,
    report: impl Fn(&str, &str),
) -> Result<PrDescription> {
    let raw = ai::generate_with_fallback(config, &config.template, prompt, &report).await?;
    let mut desc = ai::normalize_description(&raw, branch);
    if !ai::is_within_limit(&desc.body) {
        let rewrite_system = format!("{}\n\n{}", config.template, ai::REWRITE_INSTRUCTIONS);
        let rewrite_prompt = format!("## Descrição original\n\n# {}\n\n{}", desc.title, desc.body);
        let raw2 =
            ai::generate_with_fallback(config, &rewrite_system, &rewrite_prompt, &report).await?;
        desc = ai::normalize_description(&raw2, branch);
    }
    ai::validate_description(&desc)?;
    Ok(desc)
}

/// Copia body para o clipboard (best-effort).
#[must_use]
pub fn copy_to_clipboard(body: &str) -> bool {
    arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(body.to_owned()))
        .is_ok()
}

/// Classificação de uma falha ocorrida ao publicar um PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishFailureKind {
    /// O Azure respondeu recusando a operação; o PR não deve ter sido criado.
    Confirmed,
    /// A resposta não permite saber se o Azure criou o PR.
    OutcomeUnknown,
}

/// Falha de publicação pronta para a TUI apresentar e recuperar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishFailure {
    /// Mensagem acionável sem payload JSON bruto.
    pub message: String,
    /// Se é seguro assumir que não houve criação.
    pub kind: PublishFailureKind,
    /// Target em processamento quando a falha ocorreu, se conhecido.
    pub target: Option<String>,
}

/// Classifica e explica uma falha ocorrida ao criar um Pull Request.
///
/// Falhas de transporte, timeout, limitação e respostas 5xx/2xx sem payload
/// válido são tratadas como resultado incerto: o Azure pode ter criado o PR
/// antes de a resposta ser perdida.
#[must_use]
pub fn classify_publish_error(error: &AppError, target: Option<&str>) -> PublishFailure {
    let (kind, message) = match error {
        AppError::Http(_) => (
            PublishFailureKind::OutcomeUnknown,
            "não foi possível confirmar se o Azure DevOps criou o PR por causa de uma falha de rede"
                .to_owned(),
        ),
        AppError::Azure { status, message } => {
            let detail = azure_error_detail(message);
            let kind = if *status < 300 || *status == 408 || *status == 429 || *status >= 500 {
                PublishFailureKind::OutcomeUnknown
            } else {
                PublishFailureKind::Confirmed
            };
            let text = match *status {
                401 | 403 => format!(
                    "Azure DevOps recusou a criação por falta de permissão ou PAT inválido (HTTP {status}); verifique o PAT, o projeto e a permissão de criação de Pull Requests"
                ),
                408 | 429 => format!(
                    "não foi possível confirmar a criação do PR (HTTP {status}); verifique o Azure DevOps antes de reenviar"
                ),
                500..=599 => format!(
                    "não foi possível confirmar a criação do PR porque o Azure DevOps falhou (HTTP {status}); verifique o Azure DevOps antes de reenviar"
                ),
                200..=299 => format!(
                    "o Azure DevOps respondeu sucesso, mas não foi possível confirmar a criação do PR (HTTP {status}); verifique antes de reenviar"
                ),
                _ => format!("Azure DevOps recusou a criação do PR (HTTP {status})"),
            };
            (kind, append_detail(text, detail.as_str()))
        }
        AppError::Session { message } => (
            PublishFailureKind::OutcomeUnknown,
            format!("não foi possível persistir o estado da publicação: {message}"),
        ),
        _ => (PublishFailureKind::Confirmed, error.to_string()),
    };
    let target = target.map(str::to_owned);
    let message = match target.as_deref() {
        Some(target) => format!("target {target}: {message}"),
        None => message,
    };
    PublishFailure {
        message,
        kind,
        target,
    }
}

/// Procura PRs recentes que possam ter sido criados antes de uma resposta
/// perdida.
///
/// A comparação exige título, branch origem e target exatos. Quando há Work
/// Item no contexto, a relação também é consultada e exibida como critério
/// adicional. A adoção continua sendo uma decisão exclusiva da TUI.
///
/// # Errors
///
/// Propaga falhas da consulta Azure principal; relações individuais são
/// best-effort para que um candidato ainda possa ser adotado visualmente.
pub async fn find_publish_candidates(
    remote: &git::RepositoryRemote,
    branch: &str,
    work_item_id: &str,
    title: &str,
    target: &str,
) -> Result<Vec<PullRequestCandidate>> {
    let config = config::load_config()?;
    let client =
        azure::client_for_with_timeout(Some(remote), config.azure_pat.trim(), TUI_AZURE_TIMEOUT)?;
    let mut candidates = pull_requests::find_recent_pull_request_candidates(
        &client,
        &remote.project,
        &remote.repository,
        title,
        &format!("refs/heads/{branch}"),
        &format!("refs/heads/{target}"),
        work_item_id.trim(),
    )
    .await?;
    for candidate in &mut candidates {
        if candidate.url.trim().is_empty() || candidate.url.contains("/_apis/") {
            candidate.url = format!(
                "https://dev.azure.com/{}/{}/_git/{}/pullrequest/{}",
                remote.organization, remote.project, remote.repository, candidate.id
            );
        }
    }
    Ok(candidates)
}

/// Resultado da publicação sem terminal: o que foi criado e a falha, se houve.
///
/// Um target posterior pode falhar depois de outro já ter sido publicado; por
/// isso os PRs criados são devolvidos mesmo quando `error` está presente.
#[derive(Debug)]
pub struct HeadlessPublish {
    /// PRs criados, na ordem dos targets.
    pub published: Vec<pull_requests::PublishedPr>,
    /// Falha que interrompeu a publicação dos targets restantes.
    pub error: Option<AppError>,
}

/// Revisor obrigatório do target, conforme o perfil selecionado na preparação.
#[must_use]
pub fn reviewer_for(prep: &DescribePrep, target: &str) -> String {
    prep.profile
        .as_ref()
        .map(|selection| selection.reviewer_for(target))
        .unwrap_or_default()
}

/// Publica um PR por target com título e descrição já aprovados, sem TUI.
///
/// Usa os mesmos revisores e o mesmo vínculo de Work Item da publicação
/// interativa. Não faz push: a branch precisa existir no Azure DevOps.
///
/// # Errors
///
/// Retorna [`AppError::Git`] sem remote Azure e propaga a falha de criação
/// do cliente. Falhas de publicação ficam em [`HeadlessPublish::error`],
/// junto com os PRs que já tinham sido criados.
pub async fn publish_headless(
    prep: &DescribePrep,
    title: &str,
    body: &str,
) -> Result<HeadlessPublish> {
    let Some(remote) = prep.context.remote.as_ref() else {
        return Err(AppError::Git {
            message: "o repositório não tem um remote Azure DevOps em origin".to_owned(),
        });
    };
    let client = azure::client_for(Some(remote), prep.config.azure_pat.trim())?;
    let work_items: Vec<String> = if prep.work_item_id.trim().is_empty() {
        Vec::new()
    } else {
        vec![prep.work_item_id.trim().to_owned()]
    };
    let created = std::sync::Mutex::new(Vec::new());
    let on_published = |item: &pull_requests::PublishedPr| {
        if let Ok(mut list) = created.lock() {
            list.push(item.clone());
        }
    };
    let input = pull_requests::PublishInput {
        remote,
        branch: &prep.context.branch,
        targets: &prep.targets,
        title,
        body,
        work_item_ids: &work_items,
        reviewer_for: &|target| reviewer_for(prep, target),
        on_published: Some(&on_published),
        on_published_durable: None,
        on_target_started: None,
        on_target_started_durable: None,
    };
    let error = pull_requests::publish_pull_requests(&client, &input)
        .await
        .err();
    let published = created.lock().map(|list| list.clone()).unwrap_or_default();
    Ok(HeadlessPublish { published, error })
}

fn append_detail(message: String, detail: &str) -> String {
    if detail.is_empty() {
        message
    } else {
        format!("{message}: {detail}")
    }
}

fn azure_error_detail(raw: &str) -> String {
    let detail = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| first_error_message(&value))
        .unwrap_or_else(|| raw.to_owned());
    detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}

fn first_error_message(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::Object(object) => {
            for key in ["message", "Message", "errorMessage"] {
                if let Some(message) = object.get(key).and_then(serde_json::Value::as_str) {
                    if !message.trim().is_empty() {
                        return Some(message.to_owned());
                    }
                }
            }
            object.values().find_map(first_error_message)
        }
        serde_json::Value::Array(values) => values.iter().find_map(first_error_message),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preparation_without_work_item_should_not_request_functional_context() {
        let remote = None;
        let status = load_functional_context(remote, "", "").await;
        assert_eq!(status, FunctionalContextStatus::NotRequested);
    }

    fn completed(id: i64, target: &str, commit: &str) -> pull_requests::CompletedPullRequest {
        pull_requests::CompletedPullRequest {
            target: target.to_owned(),
            id,
            title: format!("PR {id}"),
            description: String::new(),
            merged_source_commit: commit.to_owned(),
        }
    }

    fn feature_context() -> ChangeContext {
        ChangeContext {
            branch: "feature/42".to_owned(),
            source_ref: "refs/heads/feature/42".to_owned(),
            base_branch: "origin/sprint/12".to_owned(),
            sprint_branch: "sprint/12".to_owned(),
            diff: "diff completo".to_owned(),
            diff_original_lines: 1,
            log: "log completo".to_owned(),
            work_item_id: "42".to_owned(),
            remote: None,
        }
    }

    #[test]
    fn follow_up_should_describe_only_changes_after_completed_pull_requests() {
        let mut context = feature_context();
        let follow_up = follow_up_from(
            &mut context,
            vec![completed(12, "dev", "abcdef1234567890")],
            |context, commits| {
                assert_eq!(commits, ["abcdef1234567890"]);
                context.diff = "diff novo".to_owned();
                Some(commits[0].clone())
            },
        )
        .expect("continuação");

        assert_eq!(context.diff, "diff novo");
        assert_eq!(follow_up.previous[0].id, 12);
        assert_eq!(
            follow_up.display_label(),
            "continuação do PR #12 (dev) · mudanças desde abcdef12"
        );
    }

    #[test]
    fn follow_up_should_be_skipped_when_git_cannot_narrow_the_context() {
        let mut context = feature_context();
        let follow_up =
            follow_up_from(&mut context, vec![completed(12, "dev", "abc")], |_, _| None);

        assert_eq!(follow_up, None);
        assert_eq!(context.diff, "diff completo");
    }

    #[test]
    fn non_interactive_functional_context_failure_should_be_actionable() {
        let status = FunctionalContextStatus::Unavailable(
            "Azure DevOps recusou a leitura do Work Item (HTTP 403)".to_owned(),
        );
        let error =
            non_interactive_functional_context_error(&status).expect("falha não interativa");
        assert_eq!(error.exit_code(), 1);
        let message = error.to_string();
        assert!(message.contains("contexto funcional não pôde ser carregado"));
        assert!(message.contains("fallback Git-only"));
        assert!(message.contains("HTTP 403"));
    }

    #[test]
    fn functional_context_error_should_not_expose_azure_response_body() {
        let error = AppError::Azure {
            status: 401,
            message: r#"{"message":"secret work item description"}"#.to_owned(),
        };
        let safe = safe_azure_error(&error);
        assert!(safe.contains("HTTP 401"));
        assert!(!safe.contains("secret work item description"));
    }

    #[test]
    fn copy_should_not_panic_on_empty() {
        // Apenas garante que a função existe e retorna bool (pode falhar sem display).
        let _ = copy_to_clipboard("teste");
    }

    #[test]
    fn selected_profile_provides_reviewers_to_desc() {
        let selection = ProfileSelection {
            profile: crate::config::ProcessProfile {
                name: "IBS Novo".to_owned(),
                program_field: "Custom.ProgramasNovo".to_owned(),
                reviewer_dev: "profile-dev@example.com".to_owned(),
                reviewer_sprint: "profile-sprint@example.com".to_owned(),
                ..crate::config::ProcessProfile::named("Agrotrace").unwrap()
            },
            program_field: "Custom.ProgramasNovo".to_owned(),
            remote: crate::git::RepositoryRemote {
                organization: "ibsbiosistemico".to_owned(),
                project: "Projeto".to_owned(),
                repository: "repo".to_owned(),
            },
        };
        assert_eq!(selection.reviewer_for("dev"), "profile-dev@example.com");
        assert_eq!(
            selection.reviewer_for("sprint/12"),
            "profile-sprint@example.com"
        );

        let mut app = crate::tui::describe_app::DescribeApp::new(
            "feature/x",
            &["dev".to_owned(), "sprint/12".to_owned()],
            "1",
            false,
            Some(crate::tui::describe_app::PublishSetup {
                reviewer_dev: selection.profile.reviewer_dev,
                reviewer_sprint: selection.profile.reviewer_sprint,
            }),
            None,
        );
        app.open_reviewers();
        assert_eq!(
            app.reviewers,
            vec!["profile-dev@example.com", "profile-sprint@example.com"]
        );
        app.reviewers[0] = "manual@example.com".to_owned();
        app.open_reviewers();
        assert_eq!(app.reviewers[0], "manual@example.com");
    }

    #[test]
    fn network_publish_failure_should_be_outcome_unknown() {
        let error = AppError::Azure {
            status: 504,
            message: "gateway timeout".to_owned(),
        };
        let failure = classify_publish_error(&error, Some("dev"));
        assert_eq!(failure.kind, PublishFailureKind::OutcomeUnknown);
        assert_eq!(failure.target.as_deref(), Some("dev"));
        assert!(failure.message.contains("target dev"));
        assert!(failure.message.contains("confirmar"));
    }

    #[test]
    fn unauthorized_publish_failure_should_explain_pat_and_permissions() {
        let error = AppError::Azure {
            status: 403,
            message: r#"{"message":"not allowed"}"#.to_owned(),
        };
        let failure = classify_publish_error(&error, None);
        assert_eq!(failure.kind, PublishFailureKind::Confirmed);
        assert!(failure.message.contains("PAT"));
        assert!(failure.message.contains("permissão"));
        assert!(failure.message.contains("not allowed"));
    }

    #[test]
    fn ambiguous_publish_errors_never_auto_retry() {
        for status in [200, 201, 408, 429, 500, 503, 599] {
            let failure = classify_publish_error(
                &AppError::Azure {
                    status,
                    message: "ambiguous".to_owned(),
                },
                Some("dev"),
            );
            assert_eq!(
                failure.kind,
                PublishFailureKind::OutcomeUnknown,
                "HTTP {status}"
            );
        }
    }
}
