using namespace System.Management.Automation.Language

Set-StrictMode -Version Latest

function Get-LocalVariableName {
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][string] $Path
    )
    $colon = $Path.IndexOf(':')
    if ($colon -lt 0) {
        return $Path
    }
    $scope = $Path.Substring(0, $colon)
    if ($scope -in 'local', 'script', 'private', 'global', 'using') {
        return $Path.Substring($colon + 1)
    }
    ''
}

function Test-SingleLetterName {
    [CmdletBinding()]
    [OutputType([bool])]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $Name
    )
    $bare = $Name.TrimStart('_')
    $bare.Length -eq 1 -and $bare -match '^[A-Za-z]$'
}

function Get-AssignmentVariable {
    [CmdletBinding()]
    [OutputType([VariableExpressionAst])]
    param(
        [Parameter(Mandatory)][ExpressionAst] $Left
    )
    if ($Left -is [VariableExpressionAst]) {
        return [VariableExpressionAst]$Left
    }
    if ($Left -is [ConvertExpressionAst]) {
        Get-AssignmentVariable -Left $Left.Child
        return
    }
    if ($Left -is [ArrayLiteralAst]) {
        foreach ($element in $Left.Elements) {
            Get-AssignmentVariable -Left $element
        }
    }
}

function Get-SingleLetterNameHit {
    [CmdletBinding()]
    [OutputType([psobject])]
    param(
        [Parameter(Mandatory)][AllowEmptyCollection()][Ast[]] $Nodes
    )
    $seen = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($node in $Nodes) {
        if ($node -is [FunctionDefinitionAst]) {
            $name = Get-LocalVariableName -Path $node.Name
            if (Test-SingleLetterName -Name $name) {
                $key = '{0}:{1}:{2}' -f $node.Extent.StartLineNumber, $node.Extent.StartColumnNumber, $name
                if ($seen.Add($key)) {
                    [pscustomobject]@{ Extent = $node.Extent; Name = $name }
                }
            }
            continue
        }
        $variables = @()
        if ($node -is [ParameterAst]) {
            $variables = @($node.Name)
        } elseif ($node -is [ForEachStatementAst]) {
            $variables = @($node.Variable)
        } elseif ($node -is [AssignmentStatementAst]) {
            $variables = @(Get-AssignmentVariable -Left $node.Left)
        }
        foreach ($variable in $variables) {
            if (-not ($variable -is [VariableExpressionAst])) {
                continue
            }
            $name = Get-LocalVariableName -Path $variable.VariablePath.UserPath
            if (Test-SingleLetterName -Name $name) {
                $extent = $variable.Extent
                $key = '{0}:{1}:{2}' -f $extent.StartLineNumber, $extent.StartColumnNumber, $name
                if ($seen.Add($key)) {
                    [pscustomobject]@{ Extent = $extent; Name = $name }
                }
            }
        }
    }
}

Export-ModuleMember -Function Get-SingleLetterNameHit
