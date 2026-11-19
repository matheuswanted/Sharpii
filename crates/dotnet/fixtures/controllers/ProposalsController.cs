using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Common;
using VendorSmart.Core.Common.Responses;
using VendorSmart.Core.CRM.Domain.Events;
using VendorSmart.Core.CRM.UseCases.Proposals;

namespace VendorSmart.Core.CRM.Endpoints;

[ApiController]
[Route("/api/v1/[controller]")]
[Authorize]
public class ProposalsController(IProposalsService proposalsService) : ControllerBase
{
    private readonly IProposalsService _proposalsService = proposalsService;

    [HttpGet()]
    [ProducesResponseType(typeof(ListView<ProposalView>), 200)]
    public async Task<VsApiResult<ListView<ProposalView>>> GetByJobId([FromQuery] long jobId)
    {
        return await _proposalsService.Get(jobId);
    }

    [HttpGet("{id}")]
    [ProducesResponseType(typeof(ProposalDetailsView), 200)]
    public async Task<VsApiResult<ProposalDetailsView>> GetById([FromRoute] long id)
    {
        return await _proposalsService.GetById(id);
    }

    [HttpPatch("{id}/award")]
    [ProducesResponseType(typeof(JobAwarded.EventData), 200)]
    public async Task<VsApiResult<JobAwarded.EventData>> Award([FromRoute] long id)
    {
        return await _proposalsService.Award(id);
    }

    [HttpPost]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> CreateProposalAsync([FromBody] CreateProposalCommand createProposalCommand)
    {
        return await _proposalsService.AddAsync(createProposalCommand);
    }

    [HttpPost("/api/v1/vendors/{vendorUuid}/jobs/{jobId:long}/proposal")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> CreateProposal(
        [FromRoute] Guid vendorUuid,
        [FromRoute] long jobId,
        [FromBody] CreateProposalCommand createProposalCommand)
    {
        createProposalCommand.VendorUuid = vendorUuid;
        createProposalCommand.JobId = jobId;
        return await _proposalsService.AddAsync(createProposalCommand);
    }

    [HttpPut("{proposalId}")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> EditProposalAsync(
        [FromRoute] long proposalId,
        [FromBody] EditProposalCommand editProposalCommand)
    {
        return await _proposalsService.EditAsync(editProposalCommand, proposalId);
    }

    [HttpPut("/api/v1/vendors/{vendorUuid}/jobs/{jobId:long}/proposal")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> UpdateProposal(
        [FromRoute] Guid vendorUuid,
        [FromRoute] long jobId,
        [FromBody] EditProposalCommand editProposalCommand)
    {
        return await _proposalsService.EditAsync(vendorUuid, jobId, editProposalCommand);
    }

    [HttpDelete("{proposalId}")]
    [Authorize(Policy = AuthorizationPolicies.Admin)]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> DeleteProposalAsync([FromRoute] long proposalId)
    {
        return await _proposalsService.RemoveAsync(proposalId);
    }

    [HttpDelete("/api/v1/vendors/{vendorUuid}/jobs/{jobId:long}/proposal")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> DeleteProposalAsync([FromRoute] Guid vendorUuid, [FromRoute] long jobId)
    {
        return await _proposalsService.RemoveAsync(vendorUuid, jobId);
    }
}
