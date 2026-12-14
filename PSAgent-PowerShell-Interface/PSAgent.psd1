@{
    RootModule           = 'PSAgent.psm1'
    ModuleVersion        = '0.5.0'
    GUID                 = '6f1c6c0e-6c1b-4f0e-9a52-3d3b7a2c9f41'
    Author               = 'psagent'
    Description          = 'Register and check psagentd endpoints.'
    PowerShellVersion    = '7.2'
    CompatiblePSEditions = @('Core')
    FunctionsToExport    = @(
        'Register-PSAgentEndpoint', 'Unregister-PSAgentEndpoint', 'Get-PSAgentEndpoint',
        'Test-PSAgentEndpoint', 'Get-PSAgentDataDirectory', 'Get-PSAgentSystemDirectory',
        'Install-PSAgentService', 'Uninstall-PSAgentService',
        'Invoke-PSA', 'Get-PSASession', 'Remove-PSASession', 'Get-PSAStatus'
    )
    CmdletsToExport      = @()
    VariablesToExport    = @()
    AliasesToExport      = @()
}
