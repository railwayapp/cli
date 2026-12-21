use graphql_client::GraphQLQuery;

type DateTime = chrono::DateTime<chrono::Utc>;
type BigInt = i64;
type EnvironmentVariables = std::collections::BTreeMap<String, Option<String>>;
//type DeploymentMeta = std::collections::BTreeMap<String, serde_json::Value>;
type DeploymentMeta = serde_json::Value;
#[allow(clippy::upper_case_acronyms)] // graphql client expects a type called JSON
type JSON = serde_json::Value;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Project.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct Project;
pub type RailwayProject = project::ProjectProject;

impl std::fmt::Display for project::ProjectProjectServicesEdges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.node.name)
    }
}

impl std::fmt::Display
    for environment_instances::EnvironmentInstancesEnvironmentServiceInstancesEdges
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.node.service_name)
    }
}

impl std::fmt::Display
    for environment_instances::EnvironmentInstancesEnvironmentServiceInstancesEdgesNode
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.service_name)
    }
}

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/UserMeta.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct UserMeta;
pub type RailwayUser = user_meta::UserMetaMe;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/TwoFactorInfo.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct TwoFactorInfo;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/UserProjects.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct UserProjects;

/// The favorited project ids for one workspace, for `railway list`.
///
/// Its own query rather than a field on `UserProjects`: favorites hang off
/// `Query`, not off a workspace, so they cannot be selected inside that
/// document — and they are optional decoration, which lets the caller drop
/// them when the API refuses without losing the project list itself.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ProjectFavorites.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct ProjectFavorites;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/VariablesForServiceDeployment.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct VariablesForServiceDeployment;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ServiceVariablesForEdit.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct ServiceVariablesForEdit;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Deployments.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct Deployments;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/DeploymentInstanceExecutions.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct DeploymentInstanceExecutions;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/DeploymentStatus.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct DeploymentStatus;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/EnvironmentLogs.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct EnvironmentLogs;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/DeploymentLogs.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct DeploymentLogs;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/HttpLogs.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct HttpLogs;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/NetworkFlowLogs.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct NetworkFlowLogs;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/DnsQueryLogs.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct DnsQueryLogs;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Domains.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct Domains;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailwayDomains.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct RailwayDomains;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailwayDomain.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct RailwayDomain;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailwayDomainByName.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct RailwayDomainByName;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailwayDomainDnsRecords.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct RailwayDomainDnsRecords;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ServiceEdgeConfig.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct ServiceEdgeConfig;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ServiceWafConfig.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct ServiceWafConfig;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/TcpProxies.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct TcpProxies;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/EgressGateways.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct EgressGateways;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/EnvironmentStagedChanges.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct EnvironmentStagedChanges;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/PrivateNetworks.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct PrivateNetworks;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/PrivateNetworkEndpoint.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct PrivateNetworkEndpoint;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/PrivateNetworkEndpointNameAvailable.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct PrivateNetworkEndpointNameAvailable;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ProjectToken.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct ProjectToken;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/BucketInstanceDetails.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct BucketInstanceDetails;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/BucketS3Credentials.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct BucketS3Credentials;

pub type SerializedTemplateConfig = serde_json::Value;
pub type EnvironmentConfig = serde_json::Value;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Template.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct Template;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/TemplateDetail.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct TemplateDetail;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/WorkspaceTemplates.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct WorkspaceTemplates;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/GitHubRepos.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct GitHubRepos;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Regions.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct Regions;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/LatestFunctionVersion.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct LatestFunctionVersion;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/EnvironmentConfig.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct GetEnvironmentConfig;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Environments.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct Environments;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/EnvironmentInstances.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct EnvironmentInstances;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/WorkflowStatus.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct WorkflowStatus;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Metrics.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct Metrics;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/HttpMetricsByStatus.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct HttpMetricsByStatus;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/HttpDurationMetrics.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct HttpDurationMetrics;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/SshPublicKeys.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct SshPublicKeys;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgent.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct CloudAgent;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentPreview.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct CloudAgentPreview;

/// Where an agent runs and what it publishes, read once for `railway ca
/// create`. Separate from `CloudAgent`, which every status poll uses.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentPlacement.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct CloudAgentPlacement;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgents.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct CloudAgents;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/MyCloudAgents.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct MyCloudAgents;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/MyCloudAgentThreads.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct MyCloudAgentThreads;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentThreadsInEnvironment.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct CloudAgentThreadsInEnvironment;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentConsoleSessions.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct CloudAgentConsoleSessions;

/// Console sessions and reported harness snapshots in one request — the
/// manage TUI's thread list, which labels each console session with what the
/// harness inside it is doing.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentSessionThreads.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct CloudAgentSessionThreads;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Sandbox.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct Sandbox;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Sandboxes.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct Sandboxes;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/SandboxTemplateBuild.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct SandboxTemplateBuild;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/SandboxCheckpoints.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct SandboxCheckpoints;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/TemplateSearch.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct TemplateSearch;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/GitHubSshKeys.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct GitHubSshKeys;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ServiceInstance.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct ServiceInstance;

type SubscriptionDeploymentStatus = super::subscriptions::deployment::DeploymentStatus;
impl From<environment_instances::DeploymentStatus> for SubscriptionDeploymentStatus {
    fn from(value: environment_instances::DeploymentStatus) -> Self {
        match value {
            environment_instances::DeploymentStatus::BUILDING => {
                SubscriptionDeploymentStatus::BUILDING
            }
            environment_instances::DeploymentStatus::CRASHED => {
                SubscriptionDeploymentStatus::CRASHED
            }
            environment_instances::DeploymentStatus::DEPLOYING => {
                SubscriptionDeploymentStatus::DEPLOYING
            }
            environment_instances::DeploymentStatus::FAILED => SubscriptionDeploymentStatus::FAILED,
            environment_instances::DeploymentStatus::INITIALIZING => {
                SubscriptionDeploymentStatus::INITIALIZING
            }
            environment_instances::DeploymentStatus::NEEDS_APPROVAL => {
                SubscriptionDeploymentStatus::NEEDS_APPROVAL
            }
            environment_instances::DeploymentStatus::QUEUED => SubscriptionDeploymentStatus::QUEUED,
            environment_instances::DeploymentStatus::REMOVED => {
                SubscriptionDeploymentStatus::REMOVED
            }
            environment_instances::DeploymentStatus::REMOVING => {
                SubscriptionDeploymentStatus::REMOVING
            }
            environment_instances::DeploymentStatus::SKIPPED => {
                SubscriptionDeploymentStatus::SKIPPED
            }
            environment_instances::DeploymentStatus::SLEEPING => {
                SubscriptionDeploymentStatus::SLEEPING
            }
            environment_instances::DeploymentStatus::SUCCESS => {
                SubscriptionDeploymentStatus::SUCCESS
            }
            environment_instances::DeploymentStatus::WAITING => {
                SubscriptionDeploymentStatus::WAITING
            }
            environment_instances::DeploymentStatus::Other(s) => {
                SubscriptionDeploymentStatus::Other(s)
            }
        }
    }
}

/// Follows what `databasePasswordReset` started on a high-availability
/// cluster, member by member.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/DatabasePasswordRotationProgress.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct DatabasePasswordRotationProgress;

/// Used by `railway postgres pitr progress`.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/GetPitrHaWorkflowProgress.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct GetPitrHaWorkflowProgress;

/// Used by `railway postgres pitr disable`'s HA precheck.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/GetPitrHaClusterReplicationHealth.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct GetPitrHaClusterReplicationHealth;

/// Used by `railway postgres pitr backup list`.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/VolumeInstanceBackupList.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct VolumeInstanceBackupList;

/// Used by `railway postgres pitr schedule list` and `backup trigger`
/// (to resolve a schedule id when `--schedule-id` is omitted).
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/VolumeInstanceBackupScheduleList.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct VolumeInstanceBackupScheduleList;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentHarnessEndpoint.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct CloudAgentHarnessEndpoint;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/TracingStatus.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct TracingStatus;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Traces.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct Traces;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/Trace.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct Trace;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentTask.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct CloudAgentTask;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentTasks.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct CloudAgentTasks;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/CloudAgentTaskModels.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct CloudAgentTaskModels;

// RailQL lives on backboard's internal schema only; these are posted to
// `/graphql/internal` (see `controllers::railql`).
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailqlQuery.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct RailqlQuery;

/// An event stream's histogram companion on its own: no rows, just how many
/// events each step holds.
#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailqlHistogram.graphql",
    response_derives = "Debug, Serialize, Clone",
    skip_serializing_none
)]
pub struct RailqlHistogram;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailqlValidate.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct RailqlValidate;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/RailqlSchema.graphql",
    response_derives = "Debug, Serialize, Clone"
)]
pub struct RailqlSchema;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ChangelogEntries.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq",
    skip_serializing_none
)]
pub struct ChangelogEntries;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/gql/schema.json",
    query_path = "src/gql/queries/strings/ChangelogEntry.graphql",
    response_derives = "Debug, Serialize, Clone, PartialEq"
)]
pub struct ChangelogEntry;
