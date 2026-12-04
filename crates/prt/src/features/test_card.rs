//! `prt test` — gera card de Test Case.
//!
//! Espelha `test_card_command.dart` + `test_card_service.dart` +
//! `test_card_models.dart` + `test_card_validation.dart`: resolve Work Item
//! pai, busca PR + exemplos, gera JSON `{title, body}`, monta criação e
//! atualiza o pai para Test QA. As decisões interativas (confirmações,
//! prompts) ficam na TUI; aqui só preparo de dados, geração e escrita.

use serde_json::Value;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::time::Duration;
use tracing::info;

use crate::ai::{self, PrDescription};
use crate::azure::pull_requests::{PublishedPr, PullRequest};
use crate::azure::work_items::TestCaseInput;
use crate::azure::{self, WorkItem, pull_requests, work_items};
use crate::cli::CliOptions;
use crate::config::{self, Config};
use crate::error::{AppError, Result};
use crate::features::describe::DescribePrep;
use crate::features::process_profiles::{self, ProfileMetadata, ProfileSelection};
use crate::git::{self, ChangeContext};

/// Limite das operações Azure acionadas pela recuperação da TUI.
const TUI_AZURE_TIMEOUT: Duration = Duration::from_secs(30);

/// Entrada de preparação do Test Case.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum TestCardRequest {
    /// Entrada pública do comando `prt test`.
    Cli(CliOptions),
    /// Entrada pública continuando após uma seleção de perfil já congelada.
    CliWithProfile {
        /// Opções originais do comando.
        options: CliOptions,
        /// Perfil escolhido antes da preparação remota.
        profile: ProfileSelection,
    },
    /// Entrada interna continuando uma publicação completa de `prt desc`.
    PublishedPr(TestCardLaunchContext),
}

/// Contexto congelado na fronteira entre a publicação do PR e o Test Case.
#[derive(Debug, Clone)]
pub struct TestCardLaunchContext {
    /// Receipt mínima do PR escolhido.
    pub published_pr: PublishedPr,
    /// Remote Azure usado pela publicação.
    pub remote: git::RepositoryRemote,
    /// ID do Work Item confirmado por `desc`, quando havia um.
    pub work_item_id: Option<i64>,
    /// Snapshot do Work Item confirmado por `desc`, quando havia um.
    pub work_item: Option<WorkItem>,
    /// Ref source retornada/esperada pelo PR.
    pub source_ref_name: String,
    /// Ref target retornada/esperada pelo PR.
    pub target_ref_name: String,
    /// Configuração resolvida para a preparação.
    pub config: Config,
    /// Os seis valores de configuração de Test Case resolvidos na origem.
    pub settings: TestSettings,
    /// Perfil de processo congelado no handoff.
    pub profile: ProfileSelection,
    /// Fingerprint do checkout no momento da publicação.
    pub fingerprint: git::GitContextFingerprint,
}

/// Valida `examples` (0-5, default 2).
///
/// # Errors
///
/// Retorna erro de CLI se fora do intervalo.
pub fn parse_examples_count(raw: Option<&str>) -> Result<usize> {
    let Some(v) = raw else { return Ok(2) };
    let n: i64 = v
        .trim()
        .parse()
        .map_err(|_| crate::error::AppError::cli("--examples inválido: use 0-5."))?;
    if !(0..=5).contains(&n) {
        return Err(crate::error::AppError::cli("--examples inválido: use 0-5."));
    }
    Ok(usize::try_from(n).unwrap_or_default())
}

/// Limite do título do card de teste: o `System.Title` do Azure DevOps aceita 255 caracteres.
///
/// O prompt pede no máximo 120; o corte só protege contra uma resposta maior.
pub const TEST_CARD_TITLE_MAX_WIDTH: usize = 255;

/// System prompt do card (texto EXATO de `testCardSystemPrompt` do Dart).
pub const TEST_CARD_SYSTEM: &str = r#"Você é um analista de QA técnico.

Gere um card de teste em português brasileiro para Azure DevOps com base no Work Item pai, no PR, nas alterações e nos exemplos fornecidos.

Retorne um objeto JSON com exatamente estes campos:
- "title": título curto, objetivo e testável, com no máximo 120 caracteres.
- "body": Markdown com estas seções, nesta ordem:
  - ## Objetivo
  - ## Cenário base
  - ## Checklist de testes
  - ## Resultado esperado

Regras:
- Não invente comportamento que não esteja sustentado pelo contexto.
- Foque em cobertura funcional, validações e regressão.
- O checklist deve ser uma lista de passos executáveis, com um item por passo.
- O resultado esperado deve ser explícito e verificável; ele será associado aos passos no Test Case.
- Não cite nomes de arquivos, classes, funções, APIs internas ou detalhes de implementação.
- Descreva apenas cenários observáveis e validáveis pelo usuário final ou pelo analista de QA."#;

/// Dados preparados para gerar/criar o card (espelha `TestCardPreparation`).
#[derive(Debug, Clone)]
pub struct TestCardPrep {
    /// Config resolvida (com overrides da CLI).
    pub config: Config,
    /// Contexto Git (branch, diff, log, remote).
    pub context: ChangeContext,
    /// Work Item pai.
    pub parent: WorkItem,
    /// ID do PR pedido (`--pr`, se informado).
    pub pr_id: Option<String>,
    /// Configuração resolvida para a entrada publicada, quando disponível.
    pub settings: Option<TestSettings>,
    /// Perfil congelado para criação, candidatos e recovery.
    pub profile: ProfileSelection,
    /// Metadata consultado antes da primeira escrita.
    pub metadata: ProfileMetadata,
    /// Alterações do PR já resumidas em texto.
    pub pr_changes: String,
    /// Exemplos de Test Case (`- #id título` por linha).
    pub examples_text: String,
    /// Prompt de usuário montado.
    pub prompt: String,
}

impl TestCardPrep {
    /// Resolve os valores da CLI para os campos disponíveis no projeto.
    ///
    /// # Errors
    ///
    /// Retorna erro se a equipe estiver vazia ou a prioridade for inválida.
    pub fn cli_settings(&self, options: &CliOptions) -> Result<TestSettings> {
        let mut settings = TestSettings::from_cli_or_profile(options, &self.profile, &self.parent)?;
        if self.metadata.program_field(&self.profile).is_none() {
            settings.program.clear();
        }
        Ok(settings)
    }
}

/// Busca o PR pedido em `--pr` (ou `None` sem a flag).
///
/// # Errors
///
/// Retorna [`AppError::Cli`] se o ID não for numérico; propaga
/// [`AppError::Azure`] em falha de rede.
async fn fetch_requested_pr(
    client: &azure::AzureClient,
    remote: &git::RepositoryRemote,
    options: &CliOptions,
) -> Result<Option<PullRequest>> {
    let pr_number: Option<i64> = options
        .pr
        .as_ref()
        .map(|id| id.as_str().parse::<i64>())
        .transpose()
        .map_err(|_| AppError::cli("--pr inválido: use um ID numérico."))?;
    match pr_number {
        Some(id) => Ok(Some(
            pull_requests::get_pull_request(client, &remote.project, &remote.repository, id)
                .await?,
        )),
        None => Ok(None),
    }
}

/// Resolve o Work Item pai: `--work-item` → branch → vinculados do PR.
///
/// # Errors
///
/// Retorna [`AppError::Cli`] com ID inválido ou pai indeterminável; propaga
/// [`AppError::Azure`] ao listar vinculados do PR.
async fn resolve_parent_id(
    client: &azure::AzureClient,
    remote: &git::RepositoryRemote,
    options: &CliOptions,
    change: &ChangeContext,
    pr: Option<&PullRequest>,
) -> Result<i64> {
    let mut parent_id: Option<i64> = options
        .work_item
        .as_ref()
        .map(|id| id.as_str().parse::<i64>())
        .transpose()
        .map_err(|_| AppError::cli("--work-item inválido: use um ID numérico."))?;
    if parent_id.is_none() && !change.work_item_id.trim().is_empty() {
        // ID vindo da branch (só dígitos pelo regex do git); se falhar,
        // cai para a resolução via PR abaixo.
        parent_id = change.work_item_id.trim().parse::<i64>().ok();
    }
    if parent_id.is_none() {
        if let Some(pulled) = pr {
            let linked = pull_requests::get_pull_request_work_item_ids(
                client,
                &remote.project,
                &remote.repository,
                pulled.pull_request_id,
            )
            .await?;
            let mut linked_items = Vec::new();
            for id in linked {
                if let Ok(item) = azure::get_work_item(client, &id.to_string()).await {
                    linked_items.push(item);
                }
            }
            parent_id = select_parent_work_item(&linked_items);
        }
    }
    parent_id.ok_or_else(|| {
        AppError::cli("não foi possível resolver o work item pai; use --work-item explicitamente")
    })
}

/// Resumo best-effort das alterações do PR (vazio sem PR ou em falha).
async fn fetch_pr_changes_text(
    client: &azure::AzureClient,
    remote: &git::RepositoryRemote,
    pr: Option<&PullRequest>,
) -> String {
    match pr {
        Some(pulled) => pull_requests::get_pull_request_changes(
            client,
            &remote.project,
            &remote.repository,
            pulled.pull_request_id,
        )
        .await
        .unwrap_or_default(),
        None => String::new(),
    }
}

/// Exemplos best-effort de Test Cases (`- #id título` por linha).
///
/// # Errors
///
/// Retorna erro de CLI se `--examples` estiver fora de 0-5.
async fn fetch_examples_text(
    client: &azure::AzureClient,
    remote: &git::RepositoryRemote,
    options: &CliOptions,
) -> Result<String> {
    let count = parse_examples_count(options.examples.as_deref())?;
    Ok(fetch_examples_text_count(client, remote, count).await)
}

/// Busca a quantidade já validada de exemplos para uma entrada estruturada.
async fn fetch_examples_text_count(
    client: &azure::AzureClient,
    remote: &git::RepositoryRemote,
    count: usize,
) -> String {
    if count == 0 {
        return String::new();
    }
    work_items::get_test_case_examples(client, &remote.project, count)
        .await
        .unwrap_or_default()
        .iter()
        .map(|item| format!("- #{} {}", item.id, item.title()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Prepara dados do card: config → PAT → Git → remote → PR → pai
/// (`--work-item` → branch → vinculados do PR) → mudanças → exemplos → prompt.
///
/// Decisões documentadas (espelham o service Dart):
/// - É `async` porque faz I/O de rede.
/// - Sem prompt interativo: pai indeterminável vira [`AppError::Cli`] pedindo
///   `--work-item` (a TUI decide confirmações).
/// - Mudanças/exemplos com falha viram texto vazio (best-effort, como o
///   `either`+`fold` do Dart); a listagem de vinculados do PR propaga erro,
///   mas item individual com falha é ignorado.
/// - Seleção do pai: menor ID não-`Test Case` (ver [`select_parent_work_item`]).
///
/// # Errors
///
/// Retorna [`AppError::Config`] sem PAT; [`AppError::Git`] sem remote;
/// [`AppError::Cli`] com IDs inválidos, `--examples` fora de 0-5 ou pai
/// indeterminável; [`AppError::Azure`] em falha de rede.
pub async fn prepare(options: &CliOptions) -> Result<TestCardPrep> {
    prepare_with_profile(options, None).await
}

/// Prepara o card reutilizando uma seleção de perfil já decidida.
///
/// # Errors
///
/// Retorna as mesmas falhas de [`prepare`]; também falha se a seleção não
/// pertencer ao remote coletado.
pub async fn prepare_with_profile(
    options: &CliOptions,
    profile: Option<ProfileSelection>,
) -> Result<TestCardPrep> {
    let request = match profile {
        Some(profile) => TestCardRequest::CliWithProfile {
            options: options.clone(),
            profile,
        },
        None => TestCardRequest::Cli(options.clone()),
    };
    prepare_request(request).await
}

/// Prepara o card a partir do comando standalone ou de um PR publicado.
///
/// # Errors
///
/// Retorna as falhas de configuração, Git, Azure e validação específicas da
/// entrada escolhida.
pub async fn prepare_request(request: TestCardRequest) -> Result<TestCardPrep> {
    match request {
        TestCardRequest::Cli(options) => prepare_cli(&options, None).await,
        TestCardRequest::CliWithProfile { options, profile } => {
            prepare_cli(&options, Some(profile)).await
        }
        TestCardRequest::PublishedPr(context) => prepare_published_pr(&context).await,
    }
}

/// Despacha uma request depois que suas dependências foram carregadas.
///
/// O dispatch fica separado do carregamento de configuração/Git para que o
/// mesmo limite de entrada seja exercitado pelos dois fluxos e pelos testes
/// com Azure/Git determinísticos.
pub(crate) async fn prepare_request_with<F>(
    request: TestCardRequest,
    config: Config,
    change: Option<ChangeContext>,
    client: &azure::AzureClient,
    collect: F,
) -> Result<TestCardPrep>
where
    F: FnOnce(&str, &str) -> Result<ChangeContext>,
{
    match request {
        TestCardRequest::Cli(options) => {
            let Some(change) = change else {
                return Err(AppError::Git {
                    message: "request CLI sem contexto Git".to_owned(),
                });
            };
            prepare_cli_with(&options, config, change, client, None).await
        }
        TestCardRequest::CliWithProfile { options, profile } => {
            let Some(change) = change else {
                return Err(AppError::Git {
                    message: "request CLI sem contexto Git".to_owned(),
                });
            };
            prepare_cli_with(&options, config, change, client, Some(profile)).await
        }
        TestCardRequest::PublishedPr(context) => {
            prepare_published_pr_with(&context, config, client, collect).await
        }
    }
}

async fn prepare_cli(
    options: &CliOptions,
    selected_profile: Option<ProfileSelection>,
) -> Result<TestCardPrep> {
    let mut config = load_config_for_execution(options)?;
    config::apply_cli_overrides(
        &mut config,
        options.provider.as_deref(),
        options.model.as_deref(),
        options.base_url.as_deref(),
        options.api_key.as_deref(),
    );
    if config.azure_pat.trim().is_empty() {
        return Err(AppError::Config {
            message: "o comando test requer AZURE_PAT ou AZURE_DEVOPS_PAT configurado".to_owned(),
        });
    }
    let change = git::collect(options.source.as_deref(), &[])?;
    let Some(remote) = change.remote.as_ref() else {
        return Err(AppError::Git {
            message: "o comando test requer um remote git do azure devops".to_owned(),
        });
    };
    let client = azure::client_for(Some(remote), config.azure_pat.trim())?;
    prepare_cli_with(options, config, change, &client, selected_profile).await
}

fn load_config_for_execution(options: &CliOptions) -> Result<Config> {
    if options.output.dry_run || options.output.raw || !std::io::stdout().is_terminal() {
        config::load_config_without_migration()
    } else {
        config::load_config()
    }
}

async fn prepare_cli_with(
    options: &CliOptions,
    config: Config,
    change: ChangeContext,
    client: &azure::AzureClient,
    selected_profile: Option<ProfileSelection>,
) -> Result<TestCardPrep> {
    let Some(remote) = change.remote.as_ref() else {
        return Err(AppError::Git {
            message: "o comando test requer um remote git do azure devops".to_owned(),
        });
    };
    // A seleção é congelada antes de qualquer leitura Azure desta preparação;
    // o onboarding externo já ocorreu na fronteira interativa do comando.
    let profile = match selected_profile {
        Some(profile) => {
            if profile.remote != *remote {
                return Err(AppError::Git {
                    message: "a seleção de perfil não corresponde ao remote local".to_owned(),
                });
            }
            profile
        }
        None => process_profiles::select(&config, remote)?,
    };
    let pr = fetch_requested_pr(client, remote, options).await?;
    let parent_id = resolve_parent_id(client, remote, options, &change, pr.as_ref()).await?;
    let parent = azure::get_work_item(client, &parent_id.to_string()).await?;
    let metadata =
        process_profiles::load_metadata(client, &remote.project, &profile, parent.work_item_type())
            .await?;
    let initial_settings = TestSettings::from_cli_or_profile(options, &profile, &parent)?;
    validate_profile_settings(&profile, &metadata, &initial_settings)?;
    let pr_changes = fetch_pr_changes_text(client, remote, pr.as_ref()).await;
    let examples_text = fetch_examples_text(client, remote, options).await?;
    let prompt = build_test_card_prompt(&parent, &change, pr.as_ref(), &pr_changes, &examples_text);
    Ok(TestCardPrep {
        config,
        context: change,
        parent,
        pr_id: options.pr.as_ref().map(|id| id.as_str().to_owned()),
        settings: None,
        profile,
        metadata,
        pr_changes,
        examples_text,
        prompt,
    })
}

/// Prepara um Test Case a partir do PR selecionado na receipt publicada.
async fn prepare_published_pr(context: &TestCardLaunchContext) -> Result<TestCardPrep> {
    let config = context.config.clone();
    if config.azure_pat.trim().is_empty() {
        return Err(AppError::Config {
            message: "o handoff do PR requer AZURE_PAT ou AZURE_DEVOPS_PAT configurado".to_owned(),
        });
    }
    if context.settings.team.trim().is_empty() {
        return Err(AppError::cli(
            "Custom.Team é obrigatório para preparar o test case.",
        ));
    }
    if !context.settings.priority.is_finite() || context.settings.priority <= 0.0 {
        return Err(AppError::cli(
            "prioridade deve ser um número positivo para preparar o test case.",
        ));
    }
    let client = azure::client_for(Some(&context.remote), config.azure_pat.trim())?;
    prepare_request_with(
        TestCardRequest::PublishedPr(context.clone()),
        config,
        None,
        &client,
        git::collect_for_refs,
    )
    .await
}

pub(crate) async fn prepare_published_pr_with<F>(
    context: &TestCardLaunchContext,
    config: Config,
    client: &azure::AzureClient,
    collect: F,
) -> Result<TestCardPrep>
where
    F: FnOnce(&str, &str) -> Result<ChangeContext>,
{
    let published = &context.published_pr;
    if published.id <= 0 {
        return Err(AppError::cli("id de PR publicado inválido"));
    }
    let pr = pull_requests::get_pull_request(
        client,
        &context.remote.project,
        &context.remote.repository,
        published.id,
    )
    .await?;
    validate_published_pr(context, &pr)?;

    let linked_ids = pull_requests::get_pull_request_work_item_ids(
        client,
        &context.remote.project,
        &context.remote.repository,
        published.id,
    )
    .await?;
    let (parent_id, parent) = if let Some(expected_id) = context.work_item_id {
        (
            expected_id,
            validate_published_work_item(
                published.id,
                expected_id,
                &linked_ids,
                context.work_item.as_ref(),
            )?,
        )
    } else {
        let mut linked_items = Vec::with_capacity(linked_ids.len());
        for id in linked_ids {
            linked_items.push(azure::get_work_item(client, &id.to_string()).await?);
        }
        let parent_id = select_parent_work_item(&linked_items).ok_or_else(|| {
            AppError::cli(
                "não foi possível resolver o work item pai vinculado ao PR; nenhuma escrita foi iniciada",
            )
        })?;
        let parent = linked_items
            .into_iter()
            .find(|item| item.id == parent_id)
            .ok_or_else(|| AppError::cli("Work Item pai não encontrado após a resolução"))?;
        (parent_id, parent)
    };
    let metadata = process_profiles::load_metadata(
        client,
        &context.remote.project,
        &context.profile,
        parent.work_item_type(),
    )
    .await?;
    validate_profile_settings(&context.profile, &metadata, &context.settings)?;
    let mut settings = context.settings.clone();
    if metadata.program_field(&context.profile).is_none() {
        settings.program.clear();
    }

    let mut change = collect(&pr.source_ref_name, &pr.target_ref_name)?;
    if change.remote.as_ref() != Some(&context.remote) {
        return Err(AppError::Git {
            message: "o remote local não corresponde ao repositório Azure do PR selecionado"
                .to_owned(),
        });
    }
    // A autoridade do prompt é o PR remoto, mesmo quando a ref foi resolvida
    // localmente ou sob `origin/` pelo coletor exato.
    change.base_branch = pr.target_ref_name.clone();
    change.source_ref = pr.source_ref_name.clone();
    change.work_item_id = parent_id.to_string();
    let pr_changes = fetch_pr_changes_text(client, &context.remote, Some(&pr)).await;
    let examples_text = fetch_examples_text_count(client, &context.remote, 2).await;
    let prompt = build_test_card_prompt(&parent, &change, Some(&pr), &pr_changes, &examples_text);
    Ok(TestCardPrep {
        config,
        context: change,
        parent,
        pr_id: Some(published.id.to_string()),
        settings: Some(settings),
        profile: context.profile.clone(),
        metadata,
        pr_changes,
        examples_text,
        prompt,
    })
}

fn validate_published_pr(context: &TestCardLaunchContext, pr: &PullRequest) -> Result<()> {
    let published = &context.published_pr;
    if pr.pull_request_id != published.id {
        return Err(AppError::cli(format!(
            "Azure retornou PR #{} em vez do PR #{} selecionado",
            pr.pull_request_id, published.id
        )));
    }
    if !pr.repository.name.trim().is_empty()
        && pr.repository.name.trim() != context.remote.repository.trim()
    {
        return Err(AppError::Git {
            message: format!(
                "o PR #{} pertence ao repositório {}, não a {}",
                published.id, pr.repository.name, context.remote.repository
            ),
        });
    }
    if !pr.repository.project.name.trim().is_empty()
        && pr.repository.project.name.trim() != context.remote.project.trim()
    {
        return Err(AppError::Git {
            message: format!(
                "o PR #{} pertence ao projeto {}, não a {}",
                published.id, pr.repository.project.name, context.remote.project
            ),
        });
    }
    if pr.source_ref_name.trim().is_empty() || pr.target_ref_name.trim().is_empty() {
        return Err(AppError::Git {
            message: format!(
                "o PR #{} não retornou sourceRefName/targetRefName válidos",
                published.id
            ),
        });
    }
    let expected_target = format!("refs/heads/{}", published.target.trim());
    if pr.target_ref_name != expected_target || pr.target_ref_name != context.target_ref_name {
        return Err(AppError::Git {
            message: format!(
                "o target remoto do PR #{} ({}) não corresponde ao target publicado {}",
                published.id, pr.target_ref_name, published.target
            ),
        });
    }
    if !context.source_ref_name.trim().is_empty() && pr.source_ref_name != context.source_ref_name {
        return Err(AppError::Git {
            message: format!(
                "a source ref do PR #{} divergiu do snapshot publicado",
                published.id
            ),
        });
    }
    Ok(())
}

fn validate_published_work_item(
    pr_id: i64,
    expected_id: i64,
    linked_ids: &[i64],
    snapshot: Option<&WorkItem>,
) -> Result<WorkItem> {
    if !linked_ids.contains(&expected_id) {
        return Err(AppError::cli(format!(
            "Work Item #{expected_id} não está vinculado ao PR #{pr_id}; a preparação foi interrompida"
        )));
    }
    let parent = snapshot.ok_or_else(|| {
        AppError::cli(format!(
            "snapshot do Work Item #{expected_id} não está disponível; a preparação foi interrompida"
        ))
    })?;
    if parent.id != expected_id {
        return Err(AppError::cli(format!(
            "snapshot do Work Item diverge do ID esperado #{expected_id}"
        )));
    }
    Ok(parent.clone())
}

/// Lê campo de texto do Work Item (`""` se ausente/não-texto; espelha `workItemText`).
#[must_use]
pub fn work_item_field<'a>(item: &'a WorkItem, field: &str) -> &'a str {
    item.field_text(field)
}

/// Escolhe o Work Item pai: menor ID não-`Test Case`; se todos forem
/// `Test Case`, o menor ID; vazio vira `None` (espelha `selectParentWorkItem`).
#[must_use]
pub fn select_parent_work_item(items: &[WorkItem]) -> Option<i64> {
    let mut ordered: Vec<&WorkItem> = items.iter().collect();
    ordered.sort_by_key(|item| item.id);
    ordered
        .iter()
        .find(|item| item.work_item_type() != "Test Case")
        .or_else(|| ordered.first())
        .copied()
        .map(|item| item.id)
}

/// Monta o prompt de usuário (espelha `buildTestCardPrompt` do Dart).
#[must_use]
pub fn build_test_card_prompt(
    parent: &WorkItem,
    change: &ChangeContext,
    pr: Option<&PullRequest>,
    pr_changes: &str,
    examples_text: &str,
) -> String {
    let mut lines = vec![
        "## Contexto do Work Item".to_owned(),
        String::new(),
        format!("ID: {}", parent.id),
        format!("Título: {}", work_item_field(parent, "System.Title")),
        format!("Tipo: {}", work_item_field(parent, "System.WorkItemType")),
    ];
    let area = work_item_field(parent, "System.AreaPath");
    let description = work_item_field(parent, "System.Description");
    if !area.is_empty() {
        lines.push(format!("Área: {area}"));
    }
    if !description.is_empty() {
        lines.push(format!("Descrição: {description}"));
    }
    if let Some(pulled) = pr {
        lines.extend([
            String::new(),
            "## Contexto do PR".to_owned(),
            String::new(),
            format!("PR ID: {}", pulled.pull_request_id),
            format!("Título: {}", pulled.title),
            format!("Branch origem: {}", pulled.source_ref_name),
            format!("Branch destino: {}", pulled.target_ref_name),
        ]);
        if !pulled.description.is_empty() {
            lines.push(format!("Descrição: {}", pulled.description));
        }
    }
    lines.extend([
        String::new(),
        "## Contexto Git".to_owned(),
        String::new(),
        format!("Branch atual: {}", change.branch),
        format!("Base: {}", change.base_branch),
    ]);
    if !pr_changes.trim().is_empty() {
        lines.extend([String::new(), "## Arquivos alterados".to_owned()]);
        lines.extend(pr_changes.lines().map(str::to_owned));
    }
    if !change.diff.is_empty() {
        lines.extend([
            String::new(),
            "## Diff resumido".to_owned(),
            String::new(),
            "```diff".to_owned(),
            change.diff.clone(),
            "```".to_owned(),
        ]);
    }
    if !change.log.is_empty() {
        lines.extend([
            String::new(),
            "## Commits".to_owned(),
            String::new(),
            "```".to_owned(),
            change.log.clone(),
            "```".to_owned(),
        ]);
    }
    if !examples_text.trim().is_empty() {
        lines.extend([
            String::new(),
            "## Exemplos de Test Case".to_owned(),
            String::new(),
        ]);
        lines.extend(examples_text.lines().map(str::to_owned));
    }
    lines.extend([
        String::new(),
        "## Instruções finais".to_owned(),
        String::new(),
        "Gere o card conforme o formato definido no system prompt.".to_owned(),
    ]);
    let mut prompt = lines.join("\n");
    prompt.push('\n');
    prompt
}

/// Gera o card via IA (fallback de providers + normalização).
///
/// Sem limite de 4000 caracteres (o card não tem o limite do PR) e sem
/// validação de seções — o formato é contrato do system prompt; a TUI pode
/// chamar [`validate_card`] antes de criar. A normalização reaproveitada
/// limita o título a [`TEST_CARD_TITLE_MAX_WIDTH`] de largura, no fim de uma
/// palavra, e limpa fences/think.
///
/// # Errors
///
/// Propaga [`AppError::Ai`] se todos os providers falharem.
pub async fn generate(prep: &TestCardPrep) -> Result<PrDescription> {
    let report = |provider: &str, model: &str| {
        info!(provider, model, "tentando gerar card de teste");
    };
    let raw =
        ai::generate_with_fallback(&prep.config, TEST_CARD_SYSTEM, &prep.prompt, report).await?;
    Ok(ai::normalize_description_with_title_limit(
        &raw,
        &format!("test-card/{}", prep.parent.id),
        TEST_CARD_TITLE_MAX_WIDTH,
    ))
}

/// Configurações de criação do Test Case (espelha `TestCardSettings`).
#[derive(Debug, Clone)]
pub struct TestSettings {
    /// `AreaPath` (`--area-path` ou `ProcessProfile.areaPath`).
    pub area_path: String,
    /// Responsável (`--assigned-to` ou `ProcessProfile.testCard.assignedTo`).
    pub assigned_to: String,
    /// `IterationPath` (`--iteration-path` ou o do pai).
    pub iteration_path: String,
    /// Prioridade (`--priority`, default 2).
    pub priority: f64,
    /// Time (`Custom.Team`, obrigatório).
    pub team: String,
    /// Programa opcional cujo `referenceName` é escolhido pelo perfil.
    pub program: String,
}

/// Campo editável da revisão da TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestSettingsField {
    /// `System.AreaPath`.
    AreaPath,
    /// `System.AssignedTo`.
    AssignedTo,
    /// `System.IterationPath`.
    IterationPath,
    /// `Microsoft.VSTS.Common.Priority`.
    Priority,
    /// `Custom.Team`.
    Team,
    /// Campo de programa definido pelo perfil.
    Program,
}

impl TestSettingsField {
    /// Índice usado pela ordem dos campos na TUI.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::AreaPath => 0,
            Self::AssignedTo => 1,
            Self::IterationPath => 2,
            Self::Priority => 3,
            Self::Team => 4,
            Self::Program => 5,
        }
    }

    /// Nome amigável mostrado ao usuário.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AreaPath => "AreaPath",
            Self::AssignedTo => "responsável (AssignedTo)",
            Self::IterationPath => "IterationPath",
            Self::Priority => "prioridade",
            Self::Team => "Custom.Team",
            Self::Program => "campo de programa",
        }
    }
}

/// Classificação de uma falha de criação.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateFailureKind {
    /// O Azure respondeu recusando a operação; o card não deve ter sido criado.
    Confirmed,
    /// A resposta não permite saber se o Azure criou o card.
    OutcomeUnknown,
}

/// Falha de criação pronta para a TUI apresentar e recuperar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateFailure {
    /// Mensagem acionável e sem o payload JSON bruto.
    pub message: String,
    /// Se é seguro assumir que não houve criação.
    pub kind: CreateFailureKind,
    /// Campo que o Azure apontou, quando identificável.
    pub field: Option<TestSettingsField>,
}

/// Possível Test Case criado antes de uma resposta perdida.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCaseCandidate {
    /// ID do Work Item.
    pub id: i64,
    /// Link navegável para o Work Item.
    pub url: String,
    /// Título exato retornado pelo Azure.
    pub title: String,
    /// Data de criação, quando o Azure a retornou.
    pub created_at: String,
    /// Se possui a relação esperada com o Work Item pai.
    pub parent_matches: bool,
    /// Quantidade de campos enviados que também coincidem.
    pub matching_fields: usize,
    /// Quantidade de campos não vazios comparáveis.
    pub comparable_fields: usize,
}

impl TestSettings {
    /// Resolve precedência CLI > config, com `IterationPath` herdado do pai e
    /// prioridade default 2 (espelha `_settings` do command Dart; sem os
    /// prompts interativos, que ficam na TUI).
    ///
    /// # Errors
    ///
    /// Retorna [`AppError::Cli`] se `--priority` não for positivo ou se
    /// `Custom.Team` estiver vazio.
    pub fn from_cli_or_config(
        options: &CliOptions,
        config: &Config,
        parent: &WorkItem,
    ) -> Result<Self> {
        let profile = legacy_profile_selection(config);
        Self::from_cli_or_profile(options, &profile, parent)
    }

    /// Resolve precedência CLI > perfil selecionado.
    ///
    /// # Errors
    ///
    /// Retorna [`AppError::Cli`] quando um valor obrigatório ou a prioridade
    /// resolvida é inválida.
    pub fn from_cli_or_profile(
        options: &CliOptions,
        profile: &ProfileSelection,
        parent: &WorkItem,
    ) -> Result<Self> {
        let team = options
            .team
            .clone()
            .unwrap_or_else(|| profile.profile.team.clone());
        if team.trim().is_empty() {
            return Err(AppError::cli(
                "Custom.Team é obrigatório para criar o test case.",
            ));
        }
        let program = options
            .program
            .clone()
            .unwrap_or_else(|| profile.profile.program.clone());
        Ok(Self {
            area_path: options
                .area_path
                .clone()
                .unwrap_or_else(|| profile.profile.area_path.clone()),
            assigned_to: options
                .assigned_to
                .clone()
                .unwrap_or_else(|| profile.profile.assigned_to.clone()),
            iteration_path: options.iteration_path.clone().unwrap_or_else(|| {
                if profile.profile.inherit_iteration_path {
                    work_item_field(parent, "System.IterationPath").to_owned()
                } else {
                    String::new()
                }
            }),
            priority: parse_priority_with_default(
                options.priority.as_deref(),
                profile.profile.priority,
            )?,
            team,
            program,
        })
    }

    /// Resolve os seis campos a partir da configuração já carregada.
    ///
    /// Esta variante é usada pelo handoff publicado, que não possui uma nova
    /// linha de comando para re-resolver os valores.
    ///
    /// # Errors
    ///
    /// Retorna erro quando `Custom.Team` está ausente ou a prioridade é inválida.
    pub fn from_config(config: &Config, parent: &WorkItem) -> Result<Self> {
        Self::from_profile(&legacy_profile_selection(config), parent)
    }

    /// Resolve settings sem uma nova linha de comando para o handoff publicado.
    ///
    /// # Errors
    ///
    /// Retorna [`AppError::Cli`] quando `Custom.Team` ou a prioridade padrão do
    /// perfil é inválida.
    pub fn from_profile(profile: &ProfileSelection, parent: &WorkItem) -> Result<Self> {
        let team = profile.profile.team.clone();
        if team.trim().is_empty() {
            return Err(AppError::cli(
                "Custom.Team é obrigatório para criar o test case.",
            ));
        }
        Ok(Self {
            area_path: profile.profile.area_path.clone(),
            assigned_to: profile.profile.assigned_to.clone(),
            iteration_path: if profile.profile.inherit_iteration_path {
                work_item_field(parent, "System.IterationPath").to_owned()
            } else {
                String::new()
            },
            priority: parse_priority_with_default(None, profile.profile.priority)?,
            team,
            program: profile.profile.program.clone(),
        })
    }
}

impl TestCardLaunchContext {
    /// Monta o contexto interno a partir da preparação de `desc`.
    ///
    /// O Work Item é carregado uma única vez em `desc`; se a leitura falhou,
    /// o ID não é convertido silenciosamente em outro pai no handoff.
    ///
    /// # Errors
    ///
    /// Retorna erro quando o remote Azure ou o ID do Work Item não pode ser
    /// representado no contrato publicado.
    pub fn from_describe(prep: &DescribePrep, published_pr: &PublishedPr) -> Result<Self> {
        let remote = prep.context.remote.clone().ok_or_else(|| AppError::Git {
            message: "remote Azure DevOps não encontrado para continuar ao Test Case".to_owned(),
        })?;
        let profile = prep.profile.clone().ok_or_else(|| AppError::Config {
            message: "perfil ativo não está disponível para continuar ao Test Case".to_owned(),
        })?;
        let work_item_id = if prep.work_item_id.trim().is_empty() {
            None
        } else {
            Some(
                prep.work_item_id
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| AppError::cli("Work Item resolvido por desc não é numérico"))?,
            )
        };
        let parent = prep.work_item.clone();
        let fallback_parent = WorkItem {
            id: 0,
            fields: std::collections::HashMap::new(),
            relations: Vec::new(),
        };
        let settings =
            TestSettings::from_profile(&profile, parent.as_ref().unwrap_or(&fallback_parent))
                .unwrap_or_else(|_| TestSettings {
                    area_path: profile.profile.area_path.clone(),
                    assigned_to: profile.profile.assigned_to.clone(),
                    iteration_path: parent.as_ref().map_or_else(String::new, |item| {
                        work_item_field(item, "System.IterationPath").to_owned()
                    }),
                    priority: profile.profile.priority,
                    team: profile.profile.team.clone(),
                    program: profile.profile.program.clone(),
                });
        Ok(Self {
            published_pr: published_pr.clone(),
            remote,
            work_item_id,
            work_item: parent,
            source_ref_name: prep.context.source_ref.clone(),
            target_ref_name: format!("refs/heads/{}", published_pr.target),
            config: prep.config.clone(),
            settings,
            profile,
            fingerprint: prep.fingerprint.clone(),
        })
    }
}

/// Classifica e explica uma falha ocorrida ao criar um Test Case.
///
/// Erros de transporte, timeout, limitação e respostas 5xx são tratados como
/// resultado incerto: o Azure pode ter criado o item antes de perder a resposta.
#[must_use]
pub fn classify_create_error(error: &AppError) -> CreateFailure {
    let (kind, detail, field) = match error {
        AppError::Http(_) => (
            CreateFailureKind::OutcomeUnknown,
            "não foi possível confirmar se o Azure DevOps criou o Test Case por causa de uma falha de rede".to_owned(),
            None,
        ),
        AppError::Azure { status, message } => {
            let detail = azure_error_detail(message);
            let field = test_settings_field(message);
            let kind = if *status < 300 || *status == 408 || *status == 429 || *status >= 500 {
                CreateFailureKind::OutcomeUnknown
            } else {
                CreateFailureKind::Confirmed
            };
            let text = match *status {
                401 | 403 => format!(
                    "Azure DevOps recusou a criação por falta de permissão ou PAT inválido (HTTP {status}); verifique o PAT e o acesso de criação de Test Cases no projeto"
                ),
                408 | 429 => format!(
                    "não foi possível confirmar a criação do Test Case (HTTP {status}); verifique o Azure DevOps antes de reenviar"
                ),
                500..=599 => format!(
                    "não foi possível confirmar a criação do Test Case porque o Azure DevOps falhou (HTTP {status}); verifique o Azure DevOps antes de reenviar"
                ),
                200..=299 => format!(
                    "o Azure DevOps respondeu sucesso, mas não foi possível confirmar a criação do Test Case (HTTP {status}); verifique antes de reenviar"
                ),
                _ => format!("Azure DevOps recusou a criação (HTTP {status})"),
            };
            (kind, append_detail(text, detail.as_str()), field)
        }
        _ => (
            CreateFailureKind::Confirmed,
            error.to_string(),
            test_settings_field(&error.to_string()),
        ),
    };
    let message = match field {
        Some(field) if matches!(kind, CreateFailureKind::Confirmed) => {
            format!("campo {}: {detail}", field.label())
        }
        _ => detail,
    };
    CreateFailure {
        message,
        kind,
        field,
    }
}

/// Explica uma falha ao atualizar o Work Item pai.
#[must_use]
pub fn describe_parent_update_error(error: &AppError) -> String {
    match error {
        AppError::Http(_) => {
            "falha de rede ao atualizar o Work Item pai; o Test Case continua criado e é seguro tentar novamente".to_owned()
        }
        AppError::Azure { status, .. } if *status == 401 || *status == 403 => format!(
            "sem permissão para atualizar o Work Item pai (HTTP {status}); verifique o PAT e o acesso de edição no projeto. O Test Case continua criado"
        ),
        AppError::Azure { status, message } => format!(
            "{}; o Test Case continua criado e é seguro tentar novamente",
            append_detail(
                format!("falha ao atualizar o Work Item pai no Azure DevOps (HTTP {status})"),
                azure_error_detail(message).as_str(),
            )
        ),
        _ => format!(
            "falha ao atualizar o Work Item pai: {error}; o Test Case continua criado e é seguro tentar novamente"
        ),
    }
}

/// Procura candidatos que possam ter sido criados antes de um timeout.
///
/// A comparação combina título exato, relação com o pai e os campos enviados.
/// A exclusão continua sendo uma decisão exclusiva da TUI, nunca desta função.
///
/// # Errors
///
/// Propaga a falha da consulta WIQL; os carregamentos individuais são
/// best-effort em [`work_items::find_test_case_candidates`].
pub async fn find_create_candidates(
    prep: &TestCardPrep,
    title: &str,
    settings: &TestSettings,
) -> Result<Vec<TestCaseCandidate>> {
    let client = current_azure_client(prep)?;
    let Some(remote) = prep.context.remote.as_ref() else {
        return Err(AppError::Git {
            message: "o comando test requer um remote git do azure devops".to_owned(),
        });
    };
    let items = work_items::find_test_case_candidates(&client, &remote.project, title).await?;
    let program_field = prep.metadata.program_field(&prep.profile);
    let mut candidates = items
        .into_iter()
        .map(|item| {
            let parent_matches = item.relations.iter().any(|relation| {
                relation.rel == "System.LinkTypes.Related"
                    && relation_id(&relation.url) == Some(prep.parent.id)
            });
            let (matching_fields, comparable_fields) = matching_settings_fields(
                &item,
                settings,
                program_field.map(|field| field.reference_name.as_str()),
            );
            TestCaseCandidate {
                id: item.id,
                url: candidate_url(prep, item.id),
                title: item.title().to_owned(),
                created_at: work_item_field(&item, "System.CreatedDate").to_owned(),
                parent_matches,
                matching_fields,
                comparable_fields,
            }
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        right
            .parent_matches
            .cmp(&left.parent_matches)
            .then_with(|| right.matching_fields.cmp(&left.matching_fields))
            .then_with(|| right.created_at.cmp(&left.created_at))
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(candidates)
}

/// Exclui um candidato pela API reversível da lixeira.
///
/// A confirmação visual e a escolha do ID acontecem na TUI antes desta função.
///
/// # Errors
///
/// Propaga falhas de configuração, autenticação e transporte.
pub async fn delete_candidate(prep: &TestCardPrep, id: i64) -> Result<()> {
    if id <= 0 {
        return Err(AppError::cli("id de Test Case inválido para exclusão"));
    }
    let client = current_azure_client(prep)?;
    let Some(remote) = prep.context.remote.as_ref() else {
        return Err(AppError::Git {
            message: "o comando test requer um remote git do azure devops".to_owned(),
        });
    };
    work_items::delete_work_item(&client, &remote.project, id).await
}

/// Cria um cliente Azure com o PAT atualmente salvo, não com o snapshot inicial.
fn current_azure_client(prep: &TestCardPrep) -> Result<azure::AzureClient> {
    let config = config::load_config()?;
    azure::client_for_with_timeout(
        prep.context.remote.as_ref(),
        config.azure_pat.trim(),
        TUI_AZURE_TIMEOUT,
    )
}

fn relation_id(url: &str) -> Option<i64> {
    url.split('?')
        .next()
        .unwrap_or(url)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|value| value.parse::<i64>().ok())
}

fn candidate_url(prep: &TestCardPrep, id: i64) -> String {
    match prep.context.remote.as_ref() {
        Some(remote) => format!(
            "https://dev.azure.com/{}/{}/_workitems/edit/{id}",
            remote.organization, remote.project
        ),
        None => format!("workitem:{id}"),
    }
}

fn matching_settings_fields(
    item: &WorkItem,
    settings: &TestSettings,
    program_field: Option<&str>,
) -> (usize, usize) {
    let priority = settings.priority.to_string();
    let expected = [
        ("System.AreaPath", settings.area_path.as_str()),
        ("System.AssignedTo", settings.assigned_to.as_str()),
        ("System.IterationPath", settings.iteration_path.as_str()),
        ("Microsoft.VSTS.Common.Priority", priority.as_str()),
        ("Custom.Team", settings.team.as_str()),
    ];
    let mut matching = 0;
    let mut comparable = 0;
    for (field, expected) in expected
        .into_iter()
        .chain(program_field.map(|field| (field, settings.program.as_str())))
    {
        if expected.trim().is_empty() {
            continue;
        }
        comparable += 1;
        if item.fields.get(field).is_some_and(|actual| {
            work_item_value_text(actual)
                .is_some_and(|actual| values_match(expected, actual.as_str()))
        }) {
            matching += 1;
        }
    }
    (matching, comparable)
}

fn work_item_value_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_owned());
    }
    if let Some(number) = value.as_f64() {
        return Some(if number.fract() == 0.0 {
            format!("{number:.0}")
        } else {
            number.to_string()
        });
    }
    value.as_object().and_then(|object| {
        ["uniqueName", "displayName"]
            .iter()
            .find_map(|key| object.get(*key).and_then(Value::as_str).map(str::to_owned))
    })
}

fn values_match(expected: &str, actual: &str) -> bool {
    let expected = expected.trim().replace(',', ".");
    let actual = actual.trim().replace(',', ".");
    expected == actual
        || expected
            .parse::<f64>()
            .ok()
            .zip(actual.parse::<f64>().ok())
            .is_some_and(|(left, right)| (left - right).abs() < f64::EPSILON)
}

fn append_detail(message: String, detail: &str) -> String {
    if detail.is_empty() {
        message
    } else {
        format!("{message}: {detail}")
    }
}

fn azure_error_detail(raw: &str) -> String {
    let detail = serde_json::from_str::<Value>(raw)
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

fn first_error_message(value: &Value) -> Option<String> {
    match value {
        Value::Object(object) => {
            for key in ["message", "Message", "errorMessage"] {
                if let Some(message) = object.get(key).and_then(Value::as_str) {
                    if !message.trim().is_empty() {
                        return Some(message.to_owned());
                    }
                }
            }
            object.values().find_map(first_error_message)
        }
        Value::Array(values) => values.iter().find_map(first_error_message),
        _ => None,
    }
}

fn test_settings_field(raw: &str) -> Option<TestSettingsField> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("custom.programasagrotrace")
        || lower.contains("programasagrotrace")
        || lower.contains("programa")
    {
        Some(TestSettingsField::Program)
    } else if lower.contains("custom.team") || lower.contains("custom_team") {
        Some(TestSettingsField::Team)
    } else if lower.contains("system.areapath") || lower.contains("area path") {
        Some(TestSettingsField::AreaPath)
    } else if lower.contains("system.assignedto") || lower.contains("assigned to") {
        Some(TestSettingsField::AssignedTo)
    } else if lower.contains("system.iterationpath") || lower.contains("iteration path") {
        Some(TestSettingsField::IterationPath)
    } else if lower.contains("microsoft.vsts.common.priority") || lower.contains("priority") {
        Some(TestSettingsField::Priority)
    } else {
        None
    }
}

/// Interpreta `--priority` (default 2; vírgula vira ponto, como `_decimal`).
///
/// # Errors
///
/// Retorna [`AppError::Cli`] se não for número positivo.
fn parse_priority_with_default(raw: Option<&str>, default: f64) -> Result<f64> {
    let Some(text) = raw.map(str::trim).filter(|t| !t.is_empty()) else {
        if default.is_finite() && default > 0.0 {
            return Ok(default);
        }
        return Err(AppError::cli(
            "prioridade padrão deve ser um número positivo.",
        ));
    };
    let number: f64 = text.replace(',', ".").parse().unwrap_or(f64::NAN);
    if number.is_finite() && number > 0.0 {
        Ok(number)
    } else {
        Err(AppError::cli("--priority deve ser um número positivo."))
    }
}

fn legacy_profile_selection(config: &Config) -> ProfileSelection {
    process_profiles::legacy_selection(
        config,
        git::RepositoryRemote {
            organization: String::new(),
            project: String::new(),
            repository: String::new(),
        },
    )
}

pub(crate) fn validate_profile_settings(
    selection: &ProfileSelection,
    metadata: &ProfileMetadata,
    settings: &TestSettings,
) -> Result<()> {
    let team = metadata
        .test_case_fields
        .iter()
        .find(|field| field.reference_name == "Custom.Team")
        .ok_or_else(|| AppError::Config {
            message:
                "validação de metadata: o field Custom.Team não existe no Work Item Type Test Case"
                    .to_owned(),
        })?;
    process_profiles::validate_field_value(team, &settings.team)?;
    if let Some(program) = metadata.program_field(selection)
        && !settings.program.trim().is_empty()
    {
        process_profiles::validate_field_value(program, &settings.program)?;
    }
    Ok(())
}

/// Valida título/corpo antes de criar (espelha `parseRequiredText`).
///
/// # Errors
///
/// Retorna [`AppError::Cli`] se algum estiver vazio.
pub fn validate_card(title: &str, body: &str) -> Result<()> {
    if title.trim().is_empty() {
        return Err(AppError::cli(
            "título é obrigatório para criar o test case.",
        ));
    }
    if body.trim().is_empty() {
        return Err(AppError::cli("corpo é obrigatório para criar o test case."));
    }
    Ok(())
}

/// Monta a entrada de criação (pura; espelha `buildCreateTestCaseInput`).
///
/// Usa o [`build_test_case_steps_xml`] existente para os steps e
/// [`markdown_to_html`] para a descrição; opcionais vazios viram `None`.
#[must_use]
pub fn build_test_case_input(
    settings: &TestSettings,
    organization: &str,
    parent_id: i64,
    title: &str,
    body: &str,
) -> TestCaseInput {
    build_test_case_input_with_program_field(
        settings,
        crate::config::AGROTRACE_PROGRAM_FIELD,
        organization,
        parent_id,
        title,
        body,
    )
}

/// Monta o payload usando o campo fixo do perfil selecionado.
#[must_use]
pub fn build_test_case_input_with_program_field(
    settings: &TestSettings,
    program_field: &str,
    organization: &str,
    parent_id: i64,
    title: &str,
    body: &str,
) -> TestCaseInput {
    let program_field = empty_to_none(program_field.trim());
    TestCaseInput {
        title: title.to_owned(),
        description_html: Some(markdown_to_html(body)),
        steps_xml: Some(build_test_case_steps_xml(body)),
        area_path: empty_to_none(&settings.area_path),
        parent_id: (parent_id > 0).then_some(parent_id),
        iteration_path: empty_to_none(&settings.iteration_path),
        priority: Some(settings.priority),
        team: empty_to_none(&settings.team),
        program: program_field
            .as_ref()
            .and_then(|_| empty_to_none(settings.program.trim())),
        program_field,
        assigned_to: {
            let trimmed = settings.assigned_to.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        },
        organization: (!organization.is_empty()).then(|| organization.to_owned()),
    }
}

/// Texto vazio vira `None` (opcionais do patch, como no Dart).
fn empty_to_none(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

/// Cria o Test Case no Azure DevOps.
///
/// # Errors
///
/// Retorna [`AppError::Cli`] se título/corpo vazios; [`AppError::Git`] sem
/// remote; propaga [`AppError::Azure`] em falha HTTP.
pub async fn create(
    prep: &TestCardPrep,
    settings: &TestSettings,
    title: &str,
    body: &str,
) -> Result<WorkItem> {
    create_with_pat_and_timeout(
        prep,
        settings,
        title,
        body,
        prep.config.azure_pat.as_str(),
        None,
    )
    .await
}

/// Cria o Test Case usando a configuração atual, para a recuperação da TUI.
///
/// Diferentemente de [`create`], relê o PAT antes de cada envio. A separação
/// preserva o comportamento dos consumidores não interativos, que continuam
/// usando o snapshot de configuração da preparação.
///
/// # Errors
///
/// Propaga os mesmos erros de [`create`].
pub async fn create_with_current_config(
    prep: &TestCardPrep,
    settings: &TestSettings,
    title: &str,
    body: &str,
) -> Result<WorkItem> {
    validate_card(title, body)?;
    let config = config::load_config()?;
    create_with_pat_and_timeout(
        prep,
        settings,
        title,
        body,
        config.azure_pat.as_str(),
        Some(TUI_AZURE_TIMEOUT),
    )
    .await
}

async fn create_with_pat_and_timeout(
    prep: &TestCardPrep,
    settings: &TestSettings,
    title: &str,
    body: &str,
    pat: &str,
    timeout: Option<Duration>,
) -> Result<WorkItem> {
    validate_card(title, body)?;
    let Some(remote) = prep.context.remote.as_ref() else {
        return Err(AppError::Git {
            message: "o comando test requer um remote git do azure devops".to_owned(),
        });
    };
    let client = match timeout {
        Some(timeout) => azure::client_for_with_timeout(Some(remote), pat, timeout)?,
        None => azure::client_for(Some(remote), pat)?,
    };
    create_with_client(prep, settings, title, body, remote, &client).await
}

async fn create_with_client(
    prep: &TestCardPrep,
    settings: &TestSettings,
    title: &str,
    body: &str,
    remote: &git::RepositoryRemote,
    client: &azure::AzureClient,
) -> Result<WorkItem> {
    validate_profile_settings(&prep.profile, &prep.metadata, settings)?;
    let program_field = prep
        .metadata
        .program_field(&prep.profile)
        .map_or("", |field| field.reference_name.as_str());
    let input = build_test_case_input_with_program_field(
        settings,
        program_field,
        &remote.organization,
        prep.parent.id,
        title,
        body,
    );
    work_items::create_test_case(client, &remote.project, &input).await
}

/// Atualiza o pai para Test QA (+ esforços opcionais em horas decimais).
///
/// # Errors
///
/// Retorna [`AppError::Cli`] se algum esforço for inválido; propaga
/// [`AppError::Azure`] em falha HTTP.
pub async fn update_parent(
    prep: &TestCardPrep,
    effort: Option<&str>,
    real_effort: Option<&str>,
) -> Result<()> {
    let client = azure::client_for(prep.context.remote.as_ref(), prep.config.azure_pat.trim())?;
    work_items::update_parent_with_transition(
        &client,
        prep.parent.id,
        prep.profile.profile.parent_transition(),
        effort,
        real_effort,
    )
    .await
}

/// Atualiza o pai usando o PAT atualmente salvo, para a recuperação da TUI.
///
/// # Errors
///
/// Propaga os mesmos erros de [`update_parent`].
pub async fn update_parent_with_current_config(
    prep: &TestCardPrep,
    effort: Option<&str>,
    real_effort: Option<&str>,
) -> Result<()> {
    let client = current_azure_client(prep)?;
    work_items::update_parent_with_transition(
        &client,
        prep.parent.id,
        prep.profile.profile.parent_transition(),
        effort,
        real_effort,
    )
    .await
}

/// Texto de `## Título` (só `##`, como o Dart; `#` sozinho é parágrafo).
fn heading_text(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("##")?;
    if !rest.starts_with(is_sep) {
        return None;
    }
    let content = rest.trim_start_matches(is_sep);
    (!content.is_empty()).then_some(content)
}

/// Separador entre marcador de lista e conteúdo (espelha `\s` nos casos reais).
fn is_sep(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Item de lista não ordenada (`-`, `*`, `+`, `•` + espaço).
fn unordered_item(line: &str) -> Option<&str> {
    let marker = line.chars().next()?;
    if !matches!(marker, '-' | '*' | '+' | '•') {
        return None;
    }
    let rest = &line[marker.len_utf8()..];
    if !rest.starts_with(is_sep) {
        return None;
    }
    let content = rest.trim_start_matches(is_sep);
    (!content.is_empty()).then_some(content)
}

/// Item de lista ordenada (`1.`/`1)` + espaço).
fn ordered_item(line: &str) -> Option<&str> {
    let end = line.find(|c: char| !c.is_ascii_digit())?;
    if end == 0 {
        return None;
    }
    let rest = line[end..]
        .strip_prefix('.')
        .or_else(|| line[end..].strip_prefix(')'))?;
    if !rest.starts_with(is_sep) {
        return None;
    }
    let content = rest.trim_start_matches(is_sep);
    (!content.is_empty()).then_some(content)
}

/// Escapa `&`, `<`, `>` (sempre antes do inline, como no Dart).
fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `` `código` `` → `<code>` via placeholders (protege o conteúdo do bold).
fn replace_code_spans(text: &str) -> String {
    if text.matches('`').count() % 2 != 0 {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut spans: Vec<&str> = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('`') else {
            break;
        };
        out.push_str(&rest[..open]);
        let _ = write!(out, "\0{}\0", spans.len());
        spans.push(&after_open[..close]);
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    let mut result = out;
    for (index, span) in spans.iter().enumerate() {
        result = result.replace(&format!("\0{index}\0"), &format!("<code>{span}</code>"));
    }
    result
}

/// `**negrito**` → `<b>` (espelha `\*\*([^*][^*]*?)\*\*` do Dart).
fn replace_bold(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("**") {
        let after = &rest[start + 2..];
        let inner = after
            .find("**")
            .map(|end| &after[..end])
            .filter(|inner| !inner.is_empty() && !inner.contains('*'));
        let Some(inner) = inner else {
            out.push_str(&rest[..=start]);
            rest = &rest[start + 1..];
            continue;
        };
        out.push_str(&rest[..start]);
        let _ = write!(out, "<b>{inner}</b>");
        rest = &after[inner.len() + 2..];
    }
    out.push_str(rest);
    out
}

/// Inline: escape → code → bold.
fn markdown_inline_to_html(value: &str) -> String {
    replace_bold(&replace_code_spans(&escape_html(value)))
}

/// Converte Markdown mínimo em HTML (espelha `markdownToHtml` do Dart).
///
/// Suporta `## ` → `<h2>`, listas `-`/`*`/`+`/`•` → `<ul>`, `1.`/`1)` →
/// `<ol>`, `**negrito**`, `` `código` `` e parágrafos, com escape de HTML.
#[must_use]
pub fn markdown_to_html(body: &str) -> String {
    let mut html = String::new();
    let mut list: Option<&str> = None;
    for line in body.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            close_open_list(&mut html, &mut list);
            continue;
        }
        if let Some(heading) = heading_text(trimmed) {
            close_open_list(&mut html, &mut list);
            let _ = writeln!(html, "<h2>{}</h2>", markdown_inline_to_html(heading));
            continue;
        }
        let item = unordered_item(trimmed)
            .map(|content| ("ul", content))
            .or_else(|| ordered_item(trimmed).map(|content| ("ol", content)));
        if let Some((tag, content)) = item {
            if list != Some(tag) {
                if let Some(open) = list.take() {
                    let _ = writeln!(html, "</{open}>");
                }
                let _ = writeln!(html, "<{tag}>");
                list = Some(tag);
            }
            let _ = writeln!(html, "<li>{}</li>", markdown_inline_to_html(content));
            continue;
        }
        close_open_list(&mut html, &mut list);
        let _ = writeln!(html, "<p>{}</p>", markdown_inline_to_html(trimmed));
    }
    close_open_list(&mut html, &mut list);
    html
}

/// Fecha a lista aberta (`</ul>`/`</ol>`), se houver.
fn close_open_list(html: &mut String, list: &mut Option<&str>) {
    if let Some(tag) = list.take() {
        let _ = writeln!(html, "</{tag}>");
    }
}

/// Converte checklist Markdown em XML de steps do Azure.
#[must_use]
pub fn build_test_case_steps_xml(body: &str) -> String {
    let mut steps = String::from("<steps id=\"0\" last=\"0\">");
    let mut id = 1;
    for line in body.lines() {
        let t = line.trim();
        let action = t
            .strip_prefix("- [ ]")
            .or_else(|| t.strip_prefix("- [x]"))
            .or_else(|| t.strip_prefix('-'))
            .map_or(t, str::trim);
        if action.is_empty() {
            continue;
        }
        let action = escape_html(action);
        let _ = write!(
            steps,
            "<step id=\"{id}\" type=\"ActionStep\"><parameterizedString isformatted=\"true\">{action}</parameterizedString><parameterizedString isformatted=\"true\">Resultado esperado: conforme especificado.</parameterizedString></step>"
        );
        id += 1;
    }
    steps.push_str("</steps>");
    steps
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};
    use std::thread::{JoinHandle, spawn};

    use super::*;
    use crate::cli::Command;
    use crate::config::ProcessProfile;
    use crate::git::RepositoryRemote;

    #[derive(Debug)]
    struct CapturedRequest {
        method: String,
        target: String,
        body: Vec<u8>,
    }

    fn spawn_json_server(
        responses: Vec<String>,
    ) -> (String, Receiver<CapturedRequest>, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let address = listener.local_addr().expect("endereço");
        let (sender, receiver) = channel();
        let handle = spawn(move || {
            for body in responses {
                let (mut stream, _) = listener.accept().expect("conexão");
                let mut bytes = Vec::new();
                let header_end;
                loop {
                    let mut chunk = [0_u8; 4096];
                    let read = stream.read(&mut chunk).expect("leitura");
                    assert!(read > 0, "cliente encerrou antes dos cabeçalhos");
                    bytes.extend_from_slice(&chunk[..read]);
                    if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                        header_end = end;
                        break;
                    }
                }
                let content_length = String::from_utf8_lossy(&bytes[..header_end])
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or_default();
                let body_start = header_end + 4;
                while bytes.len().saturating_sub(body_start) < content_length {
                    let mut chunk = [0_u8; 4096];
                    let read = stream.read(&mut chunk).expect("corpo");
                    assert!(read > 0, "cliente encerrou antes do corpo");
                    bytes.extend_from_slice(&chunk[..read]);
                }
                let headers = String::from_utf8_lossy(&bytes[..header_end]);
                let mut parts = headers
                    .lines()
                    .next()
                    .expect("request line")
                    .split_whitespace();
                sender
                    .send(CapturedRequest {
                        method: parts.next().expect("método").to_owned(),
                        target: parts.next().expect("target").to_owned(),
                        body: bytes[body_start..body_start + content_length].to_vec(),
                    })
                    .expect("captura");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).expect("resposta");
            }
        });
        (format!("http://{address}/org"), receiver, handle)
    }

    fn metadata_responses() -> Vec<String> {
        vec![
            serde_json::to_string(&serde_json::json!({
                "value": [{"name": "Test Case", "referenceName": "Microsoft.TestCase"}]
            }))
            .unwrap(),
            serde_json::to_string(&serde_json::json!({
                "value": [
                    {"referenceName": "Custom.Team", "type": "String", "required": true},
                    {"referenceName": "Custom.ProgramasAgrotrace", "type": "String", "required": true}
                ]
            }))
            .unwrap(),
            serde_json::to_string(&serde_json::json!({"value": [{"name": "Test QA"}]})).unwrap(),
        ]
    }

    fn metadata_fixture_for_profile(selection: &ProfileSelection) -> ProfileMetadata {
        ProfileMetadata {
            test_case_type: crate::azure::work_items::WorkItemTypeMetadata {
                name: "Test Case".to_owned(),
                reference_name: "Microsoft.TestCase".to_owned(),
            },
            test_case_fields: vec![
                crate::azure::work_items::WorkItemFieldMetadata {
                    reference_name: "Custom.Team".to_owned(),
                    field_type: Some("String".to_owned()),
                    required: true,
                    default_value: None,
                    allowed_values: Vec::new(),
                },
                crate::azure::work_items::WorkItemFieldMetadata {
                    reference_name: selection.program_field.clone(),
                    field_type: Some("String".to_owned()),
                    required: true,
                    default_value: None,
                    allowed_values: Vec::new(),
                },
            ],
            parent_type: "User Story".to_owned(),
            parent_states: vec![crate::azure::work_items::WorkItemStateMetadata {
                name: "Test QA".to_owned(),
            }],
        }
    }

    #[tokio::test]
    async fn metadata_validation_should_require_test_case_type() {
        let context = published_context();
        let (base_url, request_rx, server) = spawn_json_server(vec![
            serde_json::to_string(&serde_json::json!({
                "value": [{"name": "Task", "referenceName": "Microsoft.Task"}]
            }))
            .unwrap(),
        ]);
        let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
        let error = process_profiles::load_metadata(
            &client,
            &context.remote.project,
            &context.profile,
            "User Story",
        )
        .await
        .expect_err("Test Case ausente deveria bloquear");
        assert!(error.to_string().contains("Test Case"));
        assert!(error.to_string().contains("Agrotrace"));
        assert_eq!(request_rx.recv().expect("consulta de tipos").method, "GET");
        server.join().expect("servidor de tipos");
    }

    #[test]
    fn metadata_validation_should_require_supported_profile_fields() {
        let context = published_context();
        let fields = vec![
            crate::azure::work_items::WorkItemFieldMetadata {
                reference_name: "Custom.Team".to_owned(),
                field_type: Some("string".to_owned()),
                required: true,
                default_value: None,
                allowed_values: Vec::new(),
            },
            crate::azure::work_items::WorkItemFieldMetadata {
                reference_name: context.profile.program_field.clone(),
                field_type: Some("string".to_owned()),
                required: true,
                default_value: None,
                allowed_values: vec![serde_json::json!("Agrotrace")],
            },
        ];
        assert!(process_profiles::validate_schema_fields(&context.profile, &fields).is_ok());
        let mut incompatible = fields;
        incompatible[1].field_type = Some("integer".to_owned());
        assert!(process_profiles::validate_schema_fields(&context.profile, &incompatible).is_err());
    }

    #[test]
    fn metadata_validation_should_report_required_field_without_default() {
        let context = published_context();
        let metadata = ProfileMetadata {
            test_case_type: crate::azure::work_items::WorkItemTypeMetadata {
                name: "Test Case".to_owned(),
                reference_name: "Microsoft.TestCase".to_owned(),
            },
            test_case_fields: vec![
                crate::azure::work_items::WorkItemFieldMetadata {
                    reference_name: "Custom.Team".to_owned(),
                    field_type: Some("String".to_owned()),
                    required: true,
                    default_value: None,
                    allowed_values: Vec::new(),
                },
                crate::azure::work_items::WorkItemFieldMetadata {
                    reference_name: context.profile.program_field.clone(),
                    field_type: Some("String".to_owned()),
                    required: true,
                    default_value: None,
                    allowed_values: Vec::new(),
                },
            ],
            parent_type: "User Story".to_owned(),
            parent_states: vec![],
        };
        let mut settings = TestSettings {
            area_path: String::new(),
            assigned_to: String::new(),
            iteration_path: String::new(),
            priority: 2.0,
            team: String::new(),
            program: "Agrotrace".to_owned(),
        };
        let error = validate_profile_settings(&context.profile, &metadata, &settings)
            .expect_err("field obrigatório sem valor deveria falhar");
        assert!(error.to_string().contains("Custom.Team"));

        settings.team = "QA".to_owned();
        settings.program.clear();
        assert!(validate_profile_settings(&context.profile, &metadata, &settings).is_ok());
    }

    #[tokio::test]
    async fn metadata_validation_should_require_configured_parent_state() {
        let context = published_context();
        let mut responses = metadata_responses();
        responses[2] = serde_json::to_string(&serde_json::json!({"value": []})).unwrap();
        let (base_url, request_rx, server) = spawn_json_server(responses);
        let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
        let error = process_profiles::load_metadata(
            &client,
            &context.remote.project,
            &context.profile,
            "User Story",
        )
        .await
        .expect_err("estado ausente deveria bloquear");
        assert!(error.to_string().contains("Test QA"));
        assert_eq!(request_rx.iter().count(), 3);
        server.join().expect("servidor de estados");
    }

    #[tokio::test]
    async fn metadata_failure_should_prevent_creation_request() {
        let context = published_context();
        let (base_url, request_rx, server) =
            spawn_json_server(vec!["resposta com pat=nao-deve-aparecer".to_owned()]);
        let client = crate::azure::AzureClient::new_for_test(&base_url, "secret-pat");
        let error = process_profiles::load_metadata(
            &client,
            &context.remote.project,
            &context.profile,
            "User Story",
        )
        .await
        .expect_err("falha de metadata deveria bloquear");
        assert!(error.to_string().contains("validação de metadata"));
        assert!(!error.to_string().contains("secret-pat"));
        assert_eq!(
            request_rx.recv().expect("consulta de metadata").method,
            "GET"
        );
        server.join().expect("servidor de falha");
    }

    #[test]
    fn recovery_should_keep_profile_snapshot_when_pat_is_reloaded() {
        let context = published_context();
        let prep = TestCardPrep {
            config: context.config.clone(),
            context: test_change(),
            parent: context.work_item.clone().expect("pai"),
            pr_id: Some(context.published_pr.id.to_string()),
            settings: Some(context.settings.clone()),
            profile: context.profile.clone(),
            metadata: metadata_fixture_for_profile(&context.profile),
            pr_changes: String::new(),
            examples_text: String::new(),
            prompt: String::new(),
        };
        assert_eq!(prep.profile.name(), "Agrotrace");
        assert_eq!(
            prep.profile.program_field,
            crate::config::AGROTRACE_PROGRAM_FIELD
        );
        assert_eq!(prep.metadata.test_case_fields.len(), 2);
    }

    #[test]
    fn published_handoff_preserves_profile_selection() {
        let context = published_context();
        let mut change = test_change();
        change.remote = Some(context.remote.clone());
        let prep = DescribePrep {
            config: context.config.clone(),
            context: change,
            targets: vec!["dev".to_owned()],
            work_item_id: context.work_item_id.unwrap().to_string(),
            functional_context: crate::features::describe::FunctionalContextStatus::NotRequested,
            work_item: context.work_item.clone(),
            fingerprint: context.fingerprint.clone(),
            profile: Some(context.profile.clone()),
            follow_up: None,
            prompt: "prompt".to_owned(),
        };
        let launch = TestCardLaunchContext::from_describe(&prep, &context.published_pr).unwrap();

        assert_eq!(launch.profile, context.profile);
        assert_eq!(launch.settings.area_path, context.settings.area_path);
        assert_eq!(launch.settings.program, context.settings.program);
        assert_eq!(launch.remote, context.remote);
    }

    #[test]
    fn post_selection_failure_preserves_profile_for_retry() {
        let context = published_context();
        let prep = TestCardPrep {
            config: context.config.clone(),
            context: test_change(),
            parent: context.work_item.clone().unwrap(),
            pr_id: Some(context.published_pr.id.to_string()),
            settings: Some(context.settings.clone()),
            profile: context.profile.clone(),
            metadata: metadata_fixture_for_profile(&context.profile),
            pr_changes: String::new(),
            examples_text: String::new(),
            prompt: String::new(),
        };
        let selected_before_failure = prep.profile.clone();
        let failure = classify_create_error(&AppError::Azure {
            status: 500,
            message: "timeout".to_owned(),
        });

        assert_eq!(failure.kind, CreateFailureKind::OutcomeUnknown);
        assert_eq!(prep.profile, selected_before_failure);
        assert_eq!(
            prep.profile.program_field,
            crate::config::AGROTRACE_PROGRAM_FIELD
        );
    }

    #[test]
    fn examples_should_default_to_2() {
        assert_eq!(parse_examples_count(None).unwrap(), 2);
    }

    #[test]
    fn examples_should_reject_out_of_range() {
        assert!(parse_examples_count(Some("9")).is_err());
    }

    #[test]
    fn steps_xml_should_wrap_checklist() {
        let xml = build_test_case_steps_xml("- [ ] Abrir tela\n- [ ] Confirmar");
        assert!(xml.contains("ActionStep"));
        assert!(xml.contains("Abrir tela"));
    }

    #[test]
    fn steps_xml_should_escape_xml_metacharacters() {
        let xml = build_test_case_steps_xml("- [ ] Comparar A & B < C > D");
        assert!(xml.contains("Comparar A &amp; B &lt; C &gt; D"));
        assert!(!xml.contains("Comparar A & B < C > D"));
    }

    fn test_options() -> CliOptions {
        CliOptions {
            command: Command::Test,
            source: None,
            targets: Vec::new(),
            base: None,
            resume: false,
            session: None,
            work_item: None,
            provider: None,
            model: None,
            base_url: None,
            api_key: None,
            create: false,
            no_create: false,
            pr: None,
            area_path: None,
            assigned_to: None,
            iteration_path: None,
            priority: None,
            team: None,
            program: None,
            examples: None,
            output: crate::cli::OutputFlags {
                dry_run: false,
                raw: false,
                copy: true,
            },
            headless: crate::cli::HeadlessArgs::default(),
            completion_shell: None,
        }
    }

    fn test_work_item(id: i64, work_type: &str, title: &str) -> WorkItem {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "fields": {"System.Title": title, "System.WorkItemType": work_type},
        }))
        .unwrap()
    }

    fn test_change() -> ChangeContext {
        ChangeContext {
            branch: "feature/11763-x".to_owned(),
            source_ref: "refs/heads/feature/11763-x".to_owned(),
            base_branch: "dev".to_owned(),
            sprint_branch: String::new(),
            diff: "diff --git a".to_owned(),
            diff_original_lines: 1,
            log: "abc123 msg".to_owned(),
            work_item_id: "11763".to_owned(),
            remote: Some(RepositoryRemote {
                organization: "minhaorg".to_owned(),
                project: "MeuProj".to_owned(),
                repository: "meurepo".to_owned(),
            }),
        }
    }

    fn test_pr() -> PullRequest {
        PullRequest {
            pull_request_id: 99,
            title: "PR T".to_owned(),
            description: "PR desc".to_owned(),
            source_ref_name: "refs/heads/feat".to_owned(),
            target_ref_name: "refs/heads/dev".to_owned(),
            status: "active".to_owned(),
            repository: crate::azure::pull_requests::PullRequestRepository {
                id: "repo-id".to_owned(),
                name: "repo".to_owned(),
                project: crate::azure::pull_requests::PullRequestProject {
                    name: "project".to_owned(),
                },
            },
        }
    }

    fn published_context() -> TestCardLaunchContext {
        let remote = RepositoryRemote {
            organization: "org".to_owned(),
            project: "project".to_owned(),
            repository: "repo".to_owned(),
        };
        let parent = test_work_item(11763, "User Story", "Mudança funcional");
        let config = Config {
            azure_pat: "pat".to_owned(),
            profiles: vec![ProcessProfile {
                name: "Agrotrace".to_owned(),
                program_field: crate::config::AGROTRACE_PROGRAM_FIELD.to_owned(),
                area_path: "project\\QA".to_owned(),
                assigned_to: "qa@example.com".to_owned(),
                team: "DevOps".to_owned(),
                program: "Agrotrace".to_owned(),
                priority: 2.0,
                inherit_iteration_path: true,
                parent_transition: Some("Test QA".to_owned()),
                reviewer_dev: String::new(),
                reviewer_sprint: String::new(),
            }],
            default_profile: "Agrotrace".to_owned(),
            ..Config::default()
        };
        let profile = legacy_profile_selection(&config);
        TestCardLaunchContext {
            published_pr: PublishedPr {
                target: "dev".to_owned(),
                id: 99,
                url: "https://dev.azure.com/org/project/_git/repo/pullrequest/99".to_owned(),
            },
            remote,
            work_item_id: Some(parent.id),
            work_item: Some(parent),
            source_ref_name: "refs/heads/feat".to_owned(),
            target_ref_name: "refs/heads/dev".to_owned(),
            config,
            settings: TestSettings {
                area_path: "project\\QA".to_owned(),
                assigned_to: "qa@example.com".to_owned(),
                iteration_path: "project\\Sprint 12".to_owned(),
                priority: 2.0,
                team: "DevOps".to_owned(),
                program: "Agrotrace".to_owned(),
            },
            profile,
            fingerprint: crate::git::GitContextFingerprint::default(),
        }
    }

    async fn prepare_published_fixture(
        context: &TestCardLaunchContext,
    ) -> (TestCardPrep, Vec<Vec<String>>, Vec<CapturedRequest>) {
        let mut responses = vec![
            serde_json::to_string(&serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "repo", "project": {"name": "project"}},
                "sourceRefName": "refs/heads/feat",
                "targetRefName": "refs/heads/dev",
                "title": "PR T",
                "description": "PR desc"
            }))
            .unwrap(),
            serde_json::to_string(&serde_json::json!({
                "value": [{"id": 11763}]
            }))
            .unwrap(),
        ];
        responses.extend(metadata_responses());
        responses.push(serde_json::to_string(&serde_json::json!({"value": []})).unwrap());
        responses.push(serde_json::to_string(&serde_json::json!({"workItems": []})).unwrap());
        let (base_url, request_rx, server) = spawn_json_server(responses);
        let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
        let mut git_calls = Vec::new();
        let prep = prepare_published_pr_with(
            context,
            context.config.clone(),
            &client,
            |source, target| {
                crate::git::collect_for_refs_with(
                    source,
                    target,
                    |args| {
                        git_calls
                            .push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
                        match args.first().copied() {
                            Some("diff") => Ok("diff exato".to_owned()),
                            Some("log") => Ok("log exato".to_owned()),
                            _ => Ok("oid".to_owned()),
                        }
                    },
                    Some(context.remote.clone()),
                )
            },
        )
        .await
        .expect("preparação publicada");
        let mut requests = Vec::new();
        for _ in 0..7 {
            requests.push(request_rx.recv().expect("requisição Azure"));
        }
        server.join().expect("servidor Azure");
        (prep, git_calls, requests)
    }

    #[test]
    fn system_prompt_should_define_card_sections() {
        assert!(TEST_CARD_SYSTEM.contains("analista de QA"));
        assert!(TEST_CARD_SYSTEM.contains("\"title\""));
        assert!(TEST_CARD_SYSTEM.contains("no máximo 120 caracteres"));
        assert!(TEST_CARD_SYSTEM.contains("## Objetivo"));
        assert!(TEST_CARD_SYSTEM.contains("## Cenário base"));
        assert!(TEST_CARD_SYSTEM.contains("## Checklist de testes"));
        assert!(TEST_CARD_SYSTEM.contains("## Resultado esperado"));
    }

    #[test]
    fn prompt_should_contain_all_sections() {
        let parent: WorkItem = serde_json::from_value(serde_json::json!({
            "id": 11763,
            "fields": {
                "System.Title": "Minha task",
                "System.WorkItemType": "User Story",
                "System.AreaPath": "Proj\\Time",
                "System.Description": "Fazer X",
            },
        }))
        .unwrap();
        let prompt = build_test_card_prompt(
            &parent,
            &test_change(),
            Some(&test_pr()),
            "- [edit] /src/a.ts",
            "- #5 Exemplo antigo",
        );
        for section in [
            "## Contexto do Work Item",
            "ID: 11763",
            "Título: Minha task",
            "Tipo: User Story",
            "Área: Proj\\Time",
            "Descrição: Fazer X",
            "## Contexto do PR",
            "PR ID: 99",
            "Título: PR T",
            "Branch origem: refs/heads/feat",
            "Branch destino: refs/heads/dev",
            "Descrição: PR desc",
            "## Contexto Git",
            "Branch atual: feature/11763-x",
            "Base: dev",
            "## Arquivos alterados",
            "- [edit] /src/a.ts",
            "## Diff resumido",
            "```diff",
            "## Commits",
            "## Exemplos de Test Case",
            "- #5 Exemplo antigo",
            "## Instruções finais",
            "Gere o card conforme o formato definido no system prompt.",
        ] {
            assert!(prompt.contains(section), "faltou: {section}");
        }
        assert!(prompt.ends_with('\n'));
    }

    #[test]
    fn prompt_should_skip_empty_sections_without_pr() {
        let parent = test_work_item(1, "Task", "T");
        let mut change = test_change();
        change.diff = String::new();
        change.log = String::new();
        let prompt = build_test_card_prompt(&parent, &change, None, "", "");
        assert!(!prompt.contains("Contexto do PR"));
        assert!(!prompt.contains("Arquivos alterados"));
        assert!(!prompt.contains("Diff resumido"));
        assert!(!prompt.contains("Exemplos de Test Case"));
        assert!(prompt.contains("## Contexto Git"));
    }

    #[test]
    fn markdown_should_convert_headings_lists_bold_and_code() {
        let html = markdown_to_html("## Objetivo\nTexto simples");
        assert!(html.contains("<h2>Objetivo</h2>"));
        assert!(html.contains("<p>Texto simples</p>"));

        let html = markdown_to_html("- [ ] Abrir tela\n- [x] Confirmar");
        assert!(html.contains("<ul>"));
        assert!(html.contains("<li>[ ] Abrir tela</li>"));
        assert!(html.contains("</ul>"));

        let html = markdown_to_html("1. Primeiro\n2. Segundo");
        assert!(html.contains("<ol>"));
        assert!(html.contains("<li>Primeiro</li>"));

        let html = markdown_to_html("**negrito** e `código`");
        assert!(html.contains("<b>negrito</b>"));
        assert!(html.contains("<code>código</code>"));

        let html = markdown_to_html("# Não é h2");
        assert!(!html.contains("<h2>"));
        assert!(html.contains("<p># Não é h2</p>"));
    }

    #[test]
    fn markdown_should_escape_html_before_formatting() {
        let html = markdown_to_html("<script>&</script>");
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;&amp;"));
    }

    #[test]
    fn validate_card_should_reject_empty_title_or_body() {
        assert!(validate_card("", "corpo").is_err());
        assert!(validate_card("título", "  ").is_err());
        assert!(validate_card("título", "corpo").is_ok());
    }

    #[test]
    fn examples_should_accept_zero_and_five() {
        assert_eq!(parse_examples_count(Some("0")).unwrap(), 0);
        assert_eq!(parse_examples_count(Some("5")).unwrap(), 5);
        assert!(parse_examples_count(Some("6")).is_err());
        assert!(parse_examples_count(Some("abc")).is_err());
    }

    #[test]
    fn settings_should_resolve_defaults_from_selected_profile() {
        let mut profile = crate::config::ProcessProfile::named("Agrotrace").unwrap();
        profile.area_path = "Proj\\Time".to_owned();
        profile.assigned_to = "qa@x.com".to_owned();
        profile.team = "DevOps".to_owned();
        profile.program = "Agrotrace".to_owned();
        let config = Config {
            profiles: vec![profile],
            default_profile: "Agrotrace".to_owned(),
            ..Config::default()
        };
        let parent: WorkItem = serde_json::from_value(serde_json::json!({
            "id": 1,
            "fields": {"System.IterationPath": "Proj\\Sprint 12"},
        }))
        .unwrap();
        let settings = TestSettings::from_cli_or_config(&test_options(), &config, &parent).unwrap();
        assert_eq!(settings.area_path, "Proj\\Time");
        assert_eq!(settings.assigned_to, "qa@x.com");
        assert_eq!(settings.iteration_path, "Proj\\Sprint 12");
        assert!((settings.priority - 2.0).abs() < f64::EPSILON);
        assert_eq!(settings.team, "DevOps");
        assert_eq!(settings.program, "Agrotrace");
    }

    #[test]
    fn settings_should_prefer_cli_over_selected_profile() {
        let mut profile = crate::config::ProcessProfile::named("Agrotrace").unwrap();
        profile.area_path = "Cfg".to_owned();
        let config = Config {
            profiles: vec![profile],
            default_profile: "Agrotrace".to_owned(),
            ..Config::default()
        };
        let mut options = test_options();
        options.area_path = Some("Cli".to_owned());
        options.iteration_path = Some("Cli\\S1".to_owned());
        options.priority = Some("1,5".to_owned());
        options.team = Some("DevOps".to_owned());
        options.program = Some("Agrotrace".to_owned());
        let parent = test_work_item(1, "Task", "T");
        let settings = TestSettings::from_cli_or_config(&options, &config, &parent).unwrap();
        assert_eq!(settings.area_path, "Cli");
        assert_eq!(settings.iteration_path, "Cli\\S1");
        assert!((settings.priority - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn selected_profile_provides_test_settings_and_program_field() {
        let config = Config {
            profiles: vec![crate::config::ProcessProfile {
                name: "IBS Novo".to_owned(),
                program_field: "Custom.ProgramasNovo".to_owned(),
                area_path: "Perfil\\QA".to_owned(),
                assigned_to: "perfil@example.com".to_owned(),
                team: "Perfil QA".to_owned(),
                program: "Perfil".to_owned(),
                priority: 3.0,
                inherit_iteration_path: true,
                parent_transition: None,
                reviewer_dev: String::new(),
                reviewer_sprint: String::new(),
            }],
            default_profile: "IBS Novo".to_owned(),
            ..Config::default()
        };
        let remote = RepositoryRemote {
            organization: "ibsbiosistemico".to_owned(),
            project: "Projeto".to_owned(),
            repository: "repo".to_owned(),
        };
        let profile = process_profiles::select(&config, &remote).unwrap();
        let parent: WorkItem = serde_json::from_value(serde_json::json!({
            "id": 1,
            "fields": {"System.IterationPath": "Projeto\\Sprint 12"}
        }))
        .unwrap();
        let mut options = test_options();
        options.area_path = Some("CLI\\QA".to_owned());
        options.team = Some("CLI Team".to_owned());
        let settings = TestSettings::from_cli_or_profile(&options, &profile, &parent).unwrap();

        assert_eq!(settings.area_path, "CLI\\QA");
        assert_eq!(settings.assigned_to, "perfil@example.com");
        assert_eq!(settings.iteration_path, "Projeto\\Sprint 12");
        assert!((settings.priority - 3.0).abs() < f64::EPSILON);
        assert_eq!(settings.team, "CLI Team");
        assert_eq!(settings.program, "Perfil");
        assert_eq!(profile.program_field, "Custom.ProgramasNovo");
    }

    #[test]
    fn payload_uses_selected_program_field_only() {
        let settings = TestSettings {
            area_path: "Projeto\\QA".to_owned(),
            assigned_to: String::new(),
            iteration_path: String::new(),
            priority: 2.0,
            team: "QA".to_owned(),
            program: "Produto".to_owned(),
        };
        let input = build_test_case_input_with_program_field(
            &settings,
            "Custom.ProgramasNovo",
            "ibsbiosistemico",
            42,
            "Card",
            "Body",
        );
        let patch = crate::azure::work_items::build_create_patch(
            &input,
            Some("https://dev.azure.com/ibsbiosistemico/_apis/wit/workitems/42"),
        );
        let paths = patch
            .iter()
            .filter_map(|operation| operation.get("path").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert!(paths.contains(&"/fields/Custom.Team"));
        assert!(paths.contains(&"/fields/Custom.ProgramasNovo"));
        assert!(!paths.contains(&"/fields/Custom.ProgramasAgrotrace"));
    }

    #[test]
    fn parent_transition_is_optional_and_literal() {
        let with_transition = crate::azure::work_items::build_parent_patch(
            Some("Em validação"),
            Some(1.5),
            Some(2.0),
        );
        assert_eq!(
            with_transition[0]["value"],
            serde_json::json!("Em validação")
        );
        assert_eq!(with_transition.len(), 3);

        let without_transition =
            crate::azure::work_items::build_parent_patch(None, Some(1.5), Some(2.0));
        assert_eq!(without_transition.len(), 2);
        assert!(
            without_transition
                .iter()
                .all(|operation| operation["path"] != "/fields/System.State")
        );
    }

    #[test]
    fn settings_should_require_team_and_allow_empty_program() {
        let config = Config {
            profiles: vec![ProcessProfile::named("Agrotrace").unwrap()],
            default_profile: "Agrotrace".to_owned(),
            ..Config::default()
        };
        let parent = test_work_item(1, "Task", "T");
        let err = TestSettings::from_cli_or_config(&test_options(), &config, &parent).unwrap_err();
        assert!(err.to_string().contains("Custom.Team"));

        let config = Config {
            profiles: vec![ProcessProfile {
                team: "DevOps".to_owned(),
                ..ProcessProfile::named("Agrotrace").unwrap()
            }],
            default_profile: "Agrotrace".to_owned(),
            ..Config::default()
        };
        let settings = TestSettings::from_cli_or_config(&test_options(), &config, &parent)
            .expect("programa ausente é válido");
        assert!(settings.program.is_empty());
        assert!(TestSettings::from_config(&config, &parent).is_ok());
    }

    #[test]
    fn settings_should_reject_non_positive_priority() {
        let parent = test_work_item(1, "Task", "T");
        let mut options = test_options();
        options.team = Some("DevOps".to_owned());
        options.program = Some("Agrotrace".to_owned());
        options.priority = Some("0".to_owned());
        let err =
            TestSettings::from_cli_or_config(&options, &Config::default(), &parent).unwrap_err();
        assert!(err.to_string().contains("--priority"));
    }

    #[test]
    fn cli_request_should_preserve_standalone_preparation() {
        let mut options = test_options();
        options.create = true;
        options.no_create = false;
        options.source = Some("refs/heads/feature/11763-x".to_owned());
        options.work_item = Some(crate::cli::WorkItemId::parse("--work-item", "11763").unwrap());
        options.pr = Some(crate::cli::WorkItemId::parse("--pr", "99").unwrap());
        options.area_path = Some("Proj\\QA".to_owned());
        options.assigned_to = Some("qa@example.com".to_owned());
        options.iteration_path = Some("Proj\\Sprint 12".to_owned());
        options.priority = Some("1,5".to_owned());
        options.team = Some("DevOps".to_owned());
        options.program = Some("Agrotrace".to_owned());
        options.examples = Some("5".to_owned());
        let request = TestCardRequest::Cli(options);
        match request {
            TestCardRequest::Cli(actual) => {
                assert!(actual.create);
                assert!(!actual.no_create);
                assert_eq!(actual.source.as_deref(), Some("refs/heads/feature/11763-x"));
                assert_eq!(
                    actual
                        .work_item
                        .as_ref()
                        .map(crate::cli::WorkItemId::as_str),
                    Some("11763")
                );
                assert_eq!(
                    actual.pr.as_ref().map(crate::cli::WorkItemId::as_str),
                    Some("99")
                );
                assert_eq!(actual.area_path.as_deref(), Some("Proj\\QA"));
                assert_eq!(actual.assigned_to.as_deref(), Some("qa@example.com"));
                assert_eq!(actual.iteration_path.as_deref(), Some("Proj\\Sprint 12"));
                assert_eq!(actual.priority.as_deref(), Some("1,5"));
                assert_eq!(actual.team.as_deref(), Some("DevOps"));
                assert_eq!(actual.program.as_deref(), Some("Agrotrace"));
                assert_eq!(actual.examples.as_deref(), Some("5"));
                assert_eq!(actual.command, Command::Test);
            }
            TestCardRequest::CliWithProfile { .. } => {
                panic!("request standalone sem perfil foi convertido")
            }
            TestCardRequest::PublishedPr(_) => panic!("request standalone foi convertido"),
        }

        let parent = test_work_item(11763, "User Story", "Pai");
        let options = CliOptions {
            area_path: Some("Cli\\Area".to_owned()),
            assigned_to: Some("cli@example.com".to_owned()),
            iteration_path: Some("Cli\\Sprint".to_owned()),
            priority: Some("1,5".to_owned()),
            team: Some("CliTeam".to_owned()),
            program: Some("CliProgram".to_owned()),
            ..test_options()
        };
        let settings = TestSettings::from_cli_or_config(&options, &Config::default(), &parent)
            .expect("settings standalone");
        assert_eq!(settings.area_path, "Cli\\Area");
        assert_eq!(settings.assigned_to, "cli@example.com");
        assert_eq!(settings.iteration_path, "Cli\\Sprint");
        assert!((settings.priority - 1.5).abs() < f64::EPSILON);
        assert_eq!(settings.team, "CliTeam");
        assert_eq!(settings.program, "CliProgram");
    }

    #[tokio::test]
    async fn cli_request_should_create_card_when_project_has_no_program_field() {
        let mut responses = vec![
            serde_json::to_string(&serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "meurepo", "project": {"name": "MeuProj"}},
                "sourceRefName": "refs/heads/feature/11763-x",
                "targetRefName": "refs/heads/dev"
            }))
            .unwrap(),
            serde_json::to_string(&serde_json::json!({
                "id": 11763,
                "fields": {
                    "System.Title": "Pai",
                    "System.WorkItemType": "User Story",
                    "System.IterationPath": "MeuProj\\Sprint 12"
                }
            }))
            .unwrap(),
        ];
        responses.extend(metadata_responses());
        responses[3] = serde_json::json!({
            "value": [{"referenceName": "Custom.Team", "type": "String", "required": true}]
        })
        .to_string();
        responses.push(serde_json::to_string(&serde_json::json!({"value": []})).unwrap());
        responses
            .push(serde_json::json!({"id": 123, "fields": {"System.Title": "Card"}}).to_string());
        let (base_url, request_rx, server) = spawn_json_server(responses);
        let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
        let mut options = test_options();
        options.create = true;
        options.source = Some("refs/heads/feature/11763-x".to_owned());
        options.pr = Some(crate::cli::WorkItemId::parse("--pr", "99").unwrap());
        options.work_item = Some(crate::cli::WorkItemId::parse("--work-item", "11763").unwrap());
        options.area_path = Some("Cli\\QA".to_owned());
        options.assigned_to = Some("cli@example.com".to_owned());
        options.iteration_path = Some("Cli\\Sprint".to_owned());
        options.priority = Some("1,5".to_owned());
        options.team = Some("CliTeam".to_owned());
        options.program = Some("CliProgram".to_owned());
        options.examples = Some("0".to_owned());
        let mut change = test_change();
        change.source_ref = "refs/heads/feature/11763-x".to_owned();
        change.base_branch = "refs/heads/dev".to_owned();
        change.remote = Some(RepositoryRemote {
            organization: "org".to_owned(),
            project: "MeuProj".to_owned(),
            repository: "meurepo".to_owned(),
        });
        change.work_item_id = "99999".to_owned();
        let config = Config {
            azure_pat: "pat".to_owned(),
            ..Config::default()
        };
        let prep = prepare_request_with(
            TestCardRequest::Cli(options.clone()),
            config,
            Some(change),
            &client,
            |_, _| Err(AppError::cli("coleta publicada não deveria ser usada")),
        )
        .await
        .expect("preparação standalone");
        assert_eq!(prep.pr_id.as_deref(), Some("99"));
        assert_eq!(prep.parent.id, 11763);
        assert!(prep.settings.is_none());
        assert!(prep.prompt.contains("PR ID: 99"));
        assert!(prep.prompt.contains("Base: refs/heads/dev"));
        assert!(prep.cli_settings(&options).unwrap().program.is_empty());

        let original_settings =
            TestSettings::from_cli_or_profile(&options, &prep.profile, &prep.parent).unwrap();
        let created = create_with_client(
            &prep,
            &original_settings,
            "Card",
            "Validar o fluxo",
            &prep.profile.remote,
            &client,
        )
        .await
        .expect("criação standalone");
        assert_eq!(created.id, 123);

        let requests = (0..7)
            .map(|_| request_rx.recv().expect("requisição standalone"))
            .collect::<Vec<_>>();
        assert_eq!(requests[0].method, "GET");
        assert!(requests[0].target.contains("pullRequests/99"));
        assert!(requests[1].target.contains("workitems/11763"));
        assert!(requests[2].target.contains("workitemtypes"));
        assert!(requests[5].target.contains("pullRequests/99/iterations"));
        assert_eq!(requests[6].method, "POST");
        let patch: Vec<Value> = serde_json::from_slice(&requests[6].body).expect("JSON Patch");
        assert!(patch.iter().any(|op| op["path"] == "/fields/Custom.Team"));
        assert!(
            patch
                .iter()
                .all(|op| op["path"] != "/fields/Custom.ProgramasAgrotrace")
        );
        server.join().expect("servidor standalone");
    }

    #[tokio::test]
    async fn published_request_should_lookup_and_validate_selected_pr() {
        let context = published_context();
        let (prep, _, requests) = prepare_published_fixture(&published_context()).await;
        assert_eq!(prep.pr_id.as_deref(), Some("99"));
        assert_eq!(prep.parent.id, 11763);
        let request = &requests[0];
        assert_eq!(
            request.target,
            "/org/project/_apis/git/repositories/repo/pullRequests/99?api-version=7.1"
        );
        assert_eq!(request.method, "GET");
        let invalid_payloads = [
            serde_json::json!({
                "pullRequestId": 100,
                "repository": {"name": "repo", "project": {"name": "project"}},
                "sourceRefName": "refs/heads/feat",
                "targetRefName": "refs/heads/dev"
            }),
            serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "outro-repo", "project": {"name": "project"}},
                "sourceRefName": "refs/heads/feat",
                "targetRefName": "refs/heads/dev"
            }),
            serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "repo", "project": {"name": "outro-project"}},
                "sourceRefName": "refs/heads/feat",
                "targetRefName": "refs/heads/dev"
            }),
            serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "repo", "project": {"name": "project"}},
                "sourceRefName": "",
                "targetRefName": "refs/heads/dev"
            }),
            serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "repo", "project": {"name": "project"}},
                "sourceRefName": "refs/heads/feat",
                "targetRefName": "refs/heads/other"
            }),
        ];
        for payload in invalid_payloads {
            let (base_url, request_rx, server) =
                spawn_json_server(vec![serde_json::to_string(&payload).unwrap()]);
            let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
            let error =
                prepare_published_pr_with(&context, context.config.clone(), &client, |_, _| {
                    panic!("coleta não pode começar após PR inválido")
                })
                .await
                .expect_err("PR inválido deveria interromper a preparação");
            assert!(!error.to_string().is_empty());
            let request = request_rx.recv().expect("lookup do PR inválido");
            assert!(request.target.contains("pullRequests/99"));
            server.join().expect("servidor de validação");
        }
    }

    #[tokio::test]
    async fn published_request_should_use_exact_remote_source_and_target_context() {
        let (prep, calls, _) = prepare_published_fixture(&published_context()).await;
        assert_eq!(prep.context.source_ref, "refs/heads/feat");
        assert_eq!(prep.context.base_branch, "refs/heads/dev");
        assert_eq!(prep.context.diff, "diff exato");
        assert_eq!(prep.context.log, "log exato");
        assert!(calls.iter().any(|call| {
            call == &[
                "diff".to_owned(),
                "refs/heads/dev...refs/heads/feat".to_owned(),
            ]
        }));
        assert!(calls.iter().any(|call| {
            call == &[
                "log".to_owned(),
                "--oneline".to_owned(),
                "-50".to_owned(),
                "refs/heads/dev..refs/heads/feat".to_owned(),
            ]
        }));

        let mut origin_calls = Vec::new();
        let origin = crate::git::collect_for_refs_with(
            "refs/heads/feat",
            "refs/heads/dev",
            |args| {
                origin_calls.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
                if args == ["rev-parse", "--verify", "origin/feat"]
                    || args == ["rev-parse", "--verify", "origin/dev"]
                {
                    return Ok("origin oid".to_owned());
                }
                if args.first() == Some(&"diff") {
                    return Ok("origin diff".to_owned());
                }
                if args.first() == Some(&"log") {
                    return Ok("origin log".to_owned());
                }
                Err(AppError::cli("ref local ausente"))
            },
            None,
        )
        .expect("coleta por origin/<branch>");
        assert_eq!(origin.source_ref, "refs/heads/feat");
        assert_eq!(origin.base_branch, "origin/dev");
        assert!(
            origin_calls.iter().any(|call| {
                call == &["diff".to_owned(), "origin/dev...origin/feat".to_owned()]
            })
        );
        assert!(origin_calls.iter().any(|call| {
            call == &[
                "log".to_owned(),
                "--oneline".to_owned(),
                "-50".to_owned(),
                "origin/dev..origin/feat".to_owned(),
            ]
        }));
        assert!(prep.prompt.contains("PR ID: 99"));
        assert!(prep.prompt.contains("Branch origem: refs/heads/feat"));
        assert!(prep.prompt.contains("Branch destino: refs/heads/dev"));
        assert!(!prep.prompt.contains("Base: sprint/"));
        assert!(!prep.prompt.contains("Base: main"));
    }

    #[tokio::test]
    async fn published_request_should_reject_incompatible_work_item_without_fallback() {
        let context = published_context();
        for (linked_id, expected_fragment) in [(42, "não está vinculado"), (11763, "diverge")] {
            let mut mismatch_context = context.clone();
            if linked_id == 11763 {
                mismatch_context.work_item = Some(test_work_item(42, "Task", "Outro pai"));
            }
            let (base_url, request_rx, server) = spawn_json_server(vec![
                serde_json::to_string(&serde_json::json!({
                    "pullRequestId": 99,
                    "repository": {"name": "repo", "project": {"name": "project"}},
                    "sourceRefName": "refs/heads/feat",
                    "targetRefName": "refs/heads/dev"
                }))
                .unwrap(),
                serde_json::to_string(&serde_json::json!({
                    "value": [{"id": linked_id}]
                }))
                .unwrap(),
            ]);
            let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
            let error = prepare_published_pr_with(
                &mismatch_context,
                mismatch_context.config.clone(),
                &client,
                |_, _| panic!("coleta não pode começar após Work Item incompatível"),
            )
            .await
            .expect_err("Work Item incompatível deveria interromper a preparação");
            assert!(error.to_string().contains(expected_fragment));
            assert!(!error.to_string().contains("fallback"));
            for _ in 0..2 {
                assert_eq!(
                    request_rx.recv().expect("validação do Work Item").method,
                    "GET"
                );
            }
            server.join().expect("servidor de Work Item incompatível");
        }
    }

    #[tokio::test]
    async fn published_request_should_resolve_parent_from_pr_links_only_when_needed() {
        let mut context = published_context();
        context.work_item_id = None;
        context.work_item = None;
        let mut responses = vec![
            serde_json::to_string(&serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "repo", "project": {"name": "project"}},
                "sourceRefName": "refs/heads/feat",
                "targetRefName": "refs/heads/dev"
            }))
            .unwrap(),
            serde_json::to_string(&serde_json::json!({"value": [{"id": 11763}, {"id": 12000}]}))
                .unwrap(),
            serde_json::to_string(&serde_json::json!({
                "id": 11763,
                "fields": {
                    "System.Title": "Pai",
                    "System.WorkItemType": "User Story",
                    "System.IterationPath": "project\\Sprint 12"
                }
            }))
            .unwrap(),
            serde_json::to_string(&serde_json::json!({
                "id": 12000,
                "fields": {
                    "System.Title": "Caso existente",
                    "System.WorkItemType": "Test Case"
                }
            }))
            .unwrap(),
        ];
        responses.extend(metadata_responses());
        responses.push(serde_json::to_string(&serde_json::json!({"value": []})).unwrap());
        responses.push(serde_json::to_string(&serde_json::json!({"workItems": []})).unwrap());
        let (base_url, request_rx, server) = spawn_json_server(responses);
        let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
        let expected_remote = context.remote.clone();
        let mut prep_change = test_change();
        prep_change.remote = Some(expected_remote.clone());
        let prep =
            prepare_published_pr_with(&context, context.config.clone(), &client, move |_, _| {
                Ok(prep_change)
            })
            .await
            .expect("pai resolvido pelos links do PR");
        assert_eq!(prep.parent.id, 11763);
        assert_eq!(prep.context.work_item_id, "11763");
        assert_ne!(prep.parent.work_item_type(), "Test Case");
        let requests = (0..9)
            .map(|_| request_rx.recv().expect("requisição de resolução"))
            .collect::<Vec<_>>();
        assert!(requests[1].target.contains("pullRequests/99/workitems"));
        assert!(requests[2].target.contains("workitems/11763"));
        assert!(requests[3].target.contains("workitems/12000"));
        assert!(requests[4].target.contains("workitemtypes"));
        assert!(requests[7].target.contains("pullRequests/99/iterations"));
        assert!(requests[8].target.contains("_apis/wit/wiql"));
        server.join().expect("servidor de resolução");

        let mut no_parent_context = published_context();
        no_parent_context.work_item_id = None;
        no_parent_context.work_item = None;
        let (base_url, request_rx, server) = spawn_json_server(vec![
            serde_json::to_string(&serde_json::json!({
                "pullRequestId": 99,
                "repository": {"name": "repo", "project": {"name": "project"}},
                "sourceRefName": "refs/heads/feat",
                "targetRefName": "refs/heads/dev"
            }))
            .unwrap(),
            serde_json::to_string(&serde_json::json!({
                "value": []
            }))
            .unwrap(),
        ]);
        let client = crate::azure::AzureClient::new_for_test(&base_url, "pat");
        let error = prepare_published_pr_with(
            &no_parent_context,
            no_parent_context.config.clone(),
            &client,
            |_, _| panic!("coleta não pode começar sem pai resolvido"),
        )
        .await
        .expect_err("PR sem pai deveria falhar antes de Git/Azure writes");
        assert!(error.to_string().contains("nenhuma escrita foi iniciada"));
        let requests = (0..2)
            .map(|_| request_rx.recv().expect("lookup sem pai"))
            .collect::<Vec<_>>();
        assert!(requests.iter().all(|request| request.method == "GET"));
        server.join().expect("servidor sem pai");

        let items = vec![
            test_work_item(11763, "User Story", "Pai"),
            test_work_item(12000, "Test Case", "Caso"),
        ];
        assert_eq!(select_parent_work_item(&items), Some(11763));
        assert_eq!(select_parent_work_item(&[]), None);
        let no_parent = AppError::cli(
            "não foi possível resolver o work item pai vinculado ao PR; nenhuma escrita foi iniciada",
        );
        assert!(
            no_parent
                .to_string()
                .contains("nenhuma escrita foi iniciada")
        );
    }

    #[tokio::test]
    async fn published_request_should_expose_complete_launch_context_and_prompt() {
        let (prep, _, _) = prepare_published_fixture(&published_context()).await;
        assert_eq!(prep.pr_id.as_deref(), Some("99"));
        assert_eq!(
            prep.context
                .remote
                .as_ref()
                .map(|remote| remote.repository.as_str()),
            Some("repo")
        );
        assert_eq!(
            prep.context
                .remote
                .as_ref()
                .map(|remote| remote.organization.as_str()),
            Some("org")
        );
        assert_eq!(
            prep.context
                .remote
                .as_ref()
                .map(|remote| remote.project.as_str()),
            Some("project")
        );
        assert_eq!(prep.context.source_ref, "refs/heads/feat");
        assert_eq!(prep.context.base_branch, "refs/heads/dev");
        assert_eq!(prep.context.work_item_id, "11763");
        assert_eq!(prep.parent.id, 11763);
        let settings = prep.settings.as_ref().expect("settings publicados");
        assert_eq!(settings.area_path, "project\\QA");
        assert_eq!(settings.assigned_to, "qa@example.com");
        assert_eq!(settings.iteration_path, "project\\Sprint 12");
        assert!((settings.priority - 2.0).abs() < f64::EPSILON);
        assert_eq!(settings.team, "DevOps");
        assert_eq!(settings.program, "Agrotrace");
        assert!(prep.prompt.contains("PR ID: 99"));
        assert!(prep.prompt.contains("Branch origem: refs/heads/feat"));
        assert!(prep.prompt.contains("Branch destino: refs/heads/dev"));
    }

    #[tokio::test]
    async fn published_request_prepares_the_card_with_an_empty_program() {
        let mut context = published_context();
        context.settings.program.clear();

        let (prep, _, _) = prepare_published_fixture(&context).await;
        assert!(prep.settings.unwrap().program.is_empty());
        assert!(prep.prompt.contains("PR ID: 99"));
    }

    #[test]
    fn create_error_should_focus_remote_validation_field() {
        let error = AppError::Azure {
            status: 400,
            message: serde_json::json!({
                "message": "The field Custom.Team is required."
            })
            .to_string(),
        };
        let failure = classify_create_error(&error);
        assert_eq!(failure.kind, CreateFailureKind::Confirmed);
        assert_eq!(failure.field, Some(TestSettingsField::Team));
        assert!(failure.message.contains("Custom.Team"));
    }

    #[test]
    fn create_auth_error_should_explain_pat_and_project_permission() {
        let failure = classify_create_error(&AppError::Azure {
            status: 401,
            message: "Unauthorized".to_owned(),
        });
        assert_eq!(failure.kind, CreateFailureKind::Confirmed);
        assert!(failure.message.contains("PAT"));
        assert!(failure.message.contains("projeto"));
    }

    #[test]
    fn create_server_error_should_require_duplicate_check_before_retry() {
        let failure = classify_create_error(&AppError::Azure {
            status: 504,
            message: "gateway timeout".to_owned(),
        });
        assert_eq!(failure.kind, CreateFailureKind::OutcomeUnknown);
        assert!(failure.message.contains("confirmar"));
        assert!(failure.message.contains("reenviar"));
    }

    #[test]
    fn malformed_success_response_should_require_duplicate_check_before_retry() {
        let failure = classify_create_error(&AppError::Azure {
            status: 201,
            message: "resposta vazia do Azure DevOps".to_owned(),
        });
        assert_eq!(failure.kind, CreateFailureKind::OutcomeUnknown);
        assert!(failure.message.contains("respondeu sucesso"));
    }

    #[test]
    fn parent_update_error_should_preserve_created_test_case_message() {
        let message = describe_parent_update_error(&AppError::Azure {
            status: 403,
            message: "forbidden".to_owned(),
        });
        assert!(message.contains("permissão"));
        assert!(message.contains("continua criado"));
    }

    #[test]
    fn candidate_field_values_should_compare_numbers_and_identity_objects() {
        let item: WorkItem = serde_json::from_value(serde_json::json!({
            "id": 10,
            "fields": {
                "System.AreaPath": "Proj\\Time",
                "System.AssignedTo": {"uniqueName": "qa@example.com"},
                "Microsoft.VSTS.Common.Priority": 2,
                "Custom.Team": "QA"
            }
        }))
        .unwrap();
        let settings = TestSettings {
            area_path: "Proj\\Time".to_owned(),
            assigned_to: "qa@example.com".to_owned(),
            iteration_path: String::new(),
            priority: 2.0,
            team: "QA".to_owned(),
            program: String::new(),
        };
        assert_eq!(
            matching_settings_fields(
                &item,
                &settings,
                Some(crate::config::AGROTRACE_PROGRAM_FIELD)
            ),
            (4, 4)
        );
    }

    #[test]
    fn agrotrace_payload_should_keep_defaults_and_cli_overrides() {
        let mut settings = TestSettings {
            area_path: "Proj\\T".to_owned(),
            assigned_to: "  a@b.c  ".to_owned(),
            iteration_path: String::new(),
            priority: 2.0,
            team: "CliTeam".to_owned(),
            program: "CliProgram".to_owned(),
        };
        let input =
            build_test_case_input(&settings, "minhaorg", 7, "Título", "## Objetivo\nValidar X");
        assert_eq!(input.title, "Título");
        assert!(
            input
                .description_html
                .as_ref()
                .is_some_and(|h| h.contains("<h2>Objetivo</h2>"))
        );
        assert!(
            input
                .steps_xml
                .as_ref()
                .is_some_and(|x| x.contains("<steps"))
        );
        assert_eq!(input.area_path.as_deref(), Some("Proj\\T"));
        assert_eq!(input.iteration_path, None);
        assert_eq!(input.parent_id, Some(7));
        assert_eq!(input.organization.as_deref(), Some("minhaorg"));
        assert_eq!(input.assigned_to.as_deref(), Some("a@b.c"));
        let patch = crate::azure::work_items::build_create_patch(&input, None);
        assert!(patch.iter().any(|operation| {
            operation["path"] == "/fields/Custom.Team" && operation["value"] == "CliTeam"
        }));
        assert!(patch.iter().any(|operation| {
            operation["path"] == "/fields/Custom.ProgramasAgrotrace"
                && operation["value"] == "CliProgram"
        }));
        settings.program = "  ".to_owned();
        let input = build_test_case_input(&settings, "minhaorg", 7, "Título", "Validar X");
        let patch = crate::azure::work_items::build_create_patch(&input, None);
        assert!(
            patch
                .iter()
                .all(|op| op["path"] != "/fields/Custom.ProgramasAgrotrace")
        );
    }

    #[test]
    fn select_parent_should_prefer_smallest_non_test_case() {
        let items = vec![
            test_work_item(5, "Test Case", "TC"),
            test_work_item(9, "Task", "T"),
            test_work_item(3, "Bug", "B"),
        ];
        assert_eq!(select_parent_work_item(&items), Some(3));
        let only_cases = vec![
            test_work_item(8, "Test Case", "A"),
            test_work_item(4, "Test Case", "B"),
        ];
        assert_eq!(select_parent_work_item(&only_cases), Some(4));
        assert_eq!(select_parent_work_item(&[]), None);
    }
}
