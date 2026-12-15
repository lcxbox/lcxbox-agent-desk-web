import { useTranslation } from "react-i18next";
import { canOpenSetting } from "./settings-access";
import { Link } from "react-router-dom";
import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo";
import { startupModeEnum } from "@/services/types";
import { Card, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { SlidersHorizontal, Settings, FileText, Server, Key, Shield, ShieldCheck, Network, Monitor, KeyRound, Link2, Search, CalendarClock, Target, Layers3, EyeOff, Repeat, Globe, BarChart3, BookOpen, Database } from "lucide-react";
import { AiAgentIcon } from '@/components/ai-agent-icon';

export function SettingsOverview() {
    const { t } = useTranslation();
    const { data: serverInfoResp } = useQueryServerInfo();
    const serverInfo = serverInfoResp?.data;

    if (!serverInfo) {
        return null;
    }

    const isDeskServer = serverInfo.startup_mode === startupModeEnum["desk-server"];
    const isSignaling = serverInfo.startup_mode === startupModeEnum.signaling;
    const hasTurn = canOpenSetting(serverInfo, "turn");

    return (
        <div className="flex flex-col gap-8 p-6 max-w-6xl mx-auto w-full">
            <div>
                <h2 className="text-2xl font-bold tracking-tight mb-4">
                    {t('pages.settings.category.general')}
                </h2>
                <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 gap-4">
                    <Link to="/system/settings" className="block outline-none">
                        <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                            <CardHeader>
                                <div className="flex items-center gap-2">
                                    <Settings className="h-5 w-5 text-primary" />
                                    <CardTitle className="text-lg">{t('menu.settings.system')}</CardTitle>
                                </div>
                                <CardDescription className="mt-2 line-clamp-2">
                                    {t('pages.system.settings.description')}
                                </CardDescription>
                            </CardHeader>
                        </Card>
                    </Link>
                    <Link to="/system/flags" className="block outline-none">
                        <Card className="hover:bg-muted/50 transition-colors h-full">
                            <CardHeader>
                                <div className="flex items-center gap-2">
                                    <SlidersHorizontal className="h-5 w-5 text-primary" />
                                    <CardTitle className="text-lg">{t('flags.title')}</CardTitle>
                                </div>
                                <CardDescription>{t('flags.search')}</CardDescription>
                            </CardHeader>
                        </Card>
                    </Link>
                    <Link to="/system/ai-policy" className="block outline-none">
                        <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                            <CardHeader>
                                <div className="flex items-center gap-2">
                                    <ShieldCheck className="h-5 w-5 text-primary" />
                                    <CardTitle className="text-lg">{t('menu.settings.aiPolicy')}</CardTitle>
                                </div>
                                <CardDescription className="mt-2 line-clamp-2">
                                    {t(isSignaling ? 'pages.aiPolicy.aiAgent.description' : 'pages.aiPolicy.settings.description')}
                                </CardDescription>
                            </CardHeader>
                        </Card>
                    </Link>
                    <Link to="/system/log" className="block outline-none">
                        <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                            <CardHeader>
                                <div className="flex items-center gap-2">
                                    <FileText className="h-5 w-5 text-primary" />
                                    <CardTitle className="text-lg">{t('menu.settings.log')}</CardTitle>
                                </div>
                                <CardDescription className="mt-2 line-clamp-2">
                                    {t('pages.log.settings.description')}
                                </CardDescription>
                            </CardHeader>
                        </Card>
                    </Link>
                </div>
            </div>

            {!isDeskServer && (
                <div>
                    <h2 className="text-2xl font-bold tracking-tight mb-4">
                        {t('pages.settings.category.signal')}
                    </h2>
                    <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 gap-4">
                        {hasTurn && <Link to="/system/turn" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Server className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('menu.settings.turn')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">
                                        {t('pages.turn.settings.description')}
                                    </CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>}
                        <Link to="/system/signal-token" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <KeyRound className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('menu.settings.signalToken')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">
                                        {t('pages.signalToken.description')}
                                    </CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/device-codes" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Key className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('menu.settings.deviceCode')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">
                                        {t('pages.deviceCodeList.description')}
                                    </CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/ai-model" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <AiAgentIcon className="h-5 w-5 text-violet-500" />
                                        <CardTitle className="text-lg">{t('menu.settings.aiModel')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">
                                        {t('pages.aiModel.settings.description')}
                                    </CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/approval-model" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <ShieldCheck className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.approvalModel.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.approvalModel.overview')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/model-metrics-settings" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <BarChart3 className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('modelMetrics.settingsTitle')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('modelMetrics.settingsDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/web-search" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Search className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.webSearch.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.settings.overview.webSearchDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/issue-connections" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Link2 className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.issueConnections.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.issueConnections.description')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/agent-skills" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <BookOpen className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.agentSkills.platform.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.agentSkills.platform.scope')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/schedule-budget" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <CalendarClock className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('schedules.policy.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.settings.overview.scheduleBudgetDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/subagent-policy" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Layers3 className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.aiAgent.subagentPolicyTitle')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.aiAgent.subagentPolicyDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/automation-policy" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Repeat className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.aiAgent.automationPolicyTitle')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.aiAgent.automationPolicyDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/web-research-policy" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Globe className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.aiAgent.webResearchPolicyTitle')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.aiAgent.webResearchPolicyDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/goal-budget" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Target className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.aiAgent.goalBudgetPolicyTitle')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.settings.overview.goalBudgetDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/terminal-completion" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader><CardTitle className="text-lg">{t('pages.terminalCompletion.title')}</CardTitle><CardDescription>{t('pages.terminalCompletion.description')}</CardDescription></CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/context-management" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Layers3 className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.contextManagement.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.settings.overview.contextManagementDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/redaction-rules" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <EyeOff className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.redactionRules.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.settings.overview.redactionRulesDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/ai-agent-data" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Database className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('pages.aiAgentDataPolicy.title')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">{t('pages.settings.overview.aiAgentDataPolicyDescription')}</CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                    </div>
                </div>
            )}

            {!isSignaling && (
                <div>
                    <h2 className="text-2xl font-bold tracking-tight mb-4">
                        {t('pages.settings.category.desk')}
                    </h2>
                    <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 gap-4">
                        <Link to="/system/turn-client" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Network className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('menu.settings.turnClient')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">
                                        {t('pages.turnClient.settings.description')}
                                    </CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/desk-connection" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Link2 className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('menu.settings.deskConnection')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">
                                        {t('pages.deskConnection.description')}
                                    </CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        <Link to="/system/security" className="block outline-none">
                            <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                <CardHeader>
                                    <div className="flex items-center gap-2">
                                        <Shield className="h-5 w-5 text-primary" />
                                        <CardTitle className="text-lg">{t('menu.settings.security')}</CardTitle>
                                    </div>
                                    <CardDescription className="mt-2 line-clamp-2">
                                        {t('pages.system.security.description')}
                                    </CardDescription>
                                </CardHeader>
                            </Card>
                        </Link>
                        {canOpenSetting(serverInfo, "virtual-display") && (
                            <Link to="/system/virtual-display" className="block outline-none">
                                <Card className="hover:bg-muted/50 transition-colors h-full cursor-pointer">
                                    <CardHeader>
                                        <div className="flex items-center gap-2">
                                            <Monitor className="h-5 w-5 text-primary" />
                                            <CardTitle className="text-lg">{t('menu.settings.virtualDisplay')}</CardTitle>
                                        </div>
                                        <CardDescription className="mt-2 line-clamp-2">
                                            {t('pages.virtualDisplay.description')}
                                        </CardDescription>
                                    </CardHeader>
                                </Card>
                            </Link>
                        )}
                    </div>
                </div>
            )}
        </div>
    );
}
